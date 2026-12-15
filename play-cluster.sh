#!/bin/bash
# play-cluster.sh — Turnkey multi-region Knox Server cluster behind ONE UDP port.
#
# Runs N Project Zomboid 42.22.2 dedicated region servers (each with every verified knox-ferric
# optimization + DoorSlot + SaveWake + PlayerDBCommit + ChunkCache + Admission Queue + optional
# Knox Voice), the live SQLite character hand-off helper (`cross-handoff.py`), and `knox-frontdoor`
# (`--terminate`, levers A+B+C, cross-border player/equip/clothing/state/chat mirroring, vehicle-safe
# crossing deferral, persistent returning-player routing, and per-IP handshake rate limiting).
#
#   ./play-cluster.sh                  start a 2-region cluster on UDP 27450 (split x=7400)
#   KNOX_CLUSTER_REGIONS=4 KNOX_CLUSTER_GRID="7400;6000" ./play-cluster.sh   4-region 2x2 quad
#   KNOX_CLUSTER_VOICE=1 ./play-cluster.sh   enable Knox acoustic voice on every region node
#   ./play-cluster.sh status           show door, helper, and every region node's health
#   ./play-cluster.sh players          list connected players across all regions
#   ./play-cluster.sh ctl CMD          send a control command to the door (stats, latency, where U)
#   ./play-cluster.sh stop             gracefully save and stop all region nodes, helper, and door
#   ./play-cluster.sh --dry-run        validate binaries, jar, and topology without launching
#
# Join from any Project Zomboid 42.22.2 client started with -nosteam:
#   server 127.0.0.1, port 27450 (KNOX_CLUSTER_PORT).
# Walk across the region border with no disconnect and no loading screen; disconnect and reconnect
# directly to the region where you left off.
#
# Safety: sandboxed under ./sandbox/cluster (never touches ~/Zomboid or the Steam game folder),
# owner-only chmod 700 Unix control socket, holds the shared server lock while running.

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

REGIONS="${KNOX_CLUSTER_REGIONS:-2}"
PORT="${KNOX_CLUSTER_PORT:-27450}"
BASE_NODE_PORT="${KNOX_CLUSTER_NODE_BASE_PORT:-27460}"
HELPER_PORT="${KNOX_CLUSTER_HELPER_PORT:-27459}"
SPLIT_X="${KNOX_CLUSTER_SPLIT_X:-7400}"
GRID="${KNOX_CLUSTER_GRID:-}"         # e.g. "7400;6000" for 2x2 quad (4 regions)
HEAP="${KNOX_CLUSTER_HEAP:-8192m}"
MAX_PLAYERS="${KNOX_CLUSTER_MAX_PLAYERS:-500}"
CAP="${KNOX_CLUSTER_CONN_CAP:-1024}"
HZ="${KNOX_CLUSTER_TICK_HZ:-10}"
VOICE="${KNOX_CLUSTER_VOICE:-0}"
SPAWN="${KNOX_CLUSTER_SPAWN_POINT:-7396,6017,0}"
FRESH="${KNOX_CLUSTER_FRESH:-0}"

GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
JDK="${KNOX_PLAY_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"
SB="$ROOT/sandbox"
CL="$SB/cluster"
PIN="${KNOX_PLAY_PIN:-$SB/play/pinned}"
AGENT_SRC="$SB/pinned-agent-abi4/libferric.dylib"
FERRIC_CLI="$SB/pinned-agent-abi4/ferric"
DOOR_BIN="${KNOX_CLUSTER_DOOR_BIN:-$ROOT/target/release/knox-frontdoor}"
HANDOFF="$ROOT/crates/knox-frontdoor/tools/cross-handoff.py"
LOCK_DIR="$HOME/knox-acoustics-rebuild/verify/sandbox/.server-lock"
PURPOSE_FILE="${KNOX_PROBE_PURPOSE_FILE:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/server-lock-purpose.txt}"
CTL_DIR="$CL/ctl"
CTL_SOCK="$CTL_DIR/door.sock"
SLOT_DIR="$CL/slots"
STATE_FILE="$CL/player_homes.tsv"

fail() { printf '\nplay-cluster: FAILED: %s\n' "$*" >&2; exit 1; }
pid_alive() { [ -f "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }

ctl_cmd() {
    python3 -I - "$CTL_SOCK" "$*" <<'PY'
import socket, sys
sock_path, cmd = sys.argv[1], sys.argv[2]
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.settimeout(4.0)
    s.connect(sock_path)
    s.sendall((cmd + "\n").encode())
    s.shutdown(socket.SHUT_WR)
    chunks = []
    while True:
        b = s.recv(65536)
        if not b:
            break
        chunks.append(b)
    out = b"".join(chunks).decode(errors="replace")
    sys.stdout.write(out if out.endswith("\n") else out + "\n")
PY
}

DRY_RUN=0
case "${1:-start}" in
    ctl)
        shift
        [ -S "$CTL_SOCK" ] || fail "cluster door is not running (no $CTL_SOCK)"
        ctl_cmd "$*"
        exit 0 ;;
    players)
        [ -S "$CTL_SOCK" ] || fail "cluster door is not running (no $CTL_SOCK)"
        ctl_cmd "players"
        exit 0 ;;
    status)
        if pid_alive "$CL/door.pid"; then
            echo "play-cluster: frontdoor RUNNING (pid $(cat "$CL/door.pid"), port $PORT)"
            [ -S "$CTL_SOCK" ] && ctl_cmd "stats" || true
        else
            echo "play-cluster: frontdoor STOPPED"
        fi
        if pid_alive "$CL/helper.pid"; then
            echo "play-cluster: handoff helper RUNNING (pid $(cat "$CL/helper.pid"), udp $HELPER_PORT)"
        else
            echo "play-cluster: handoff helper STOPPED"
        fi
        for d in "$CL"/node-*; do
            [ -d "$d" ] || continue
            b=$(basename "$d")
            if pid_alive "$d/server.pid"; then
                echo "play-cluster: $b RUNNING (pid $(cat "$d/server.pid"))"
            else
                echo "play-cluster: $b STOPPED"
            fi
        done
        exit 0 ;;
    stop)
        echo "play-cluster: stopping cluster ..."
        if pid_alive "$CL/door.pid"; then
            kill "$(cat "$CL/door.pid")" 2>/dev/null || true
        fi
        if pid_alive "$CL/helper.pid"; then
            python3 -I -c "import socket; s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.sendto(b'quit',('127.0.0.1',$HELPER_PORT))" 2>/dev/null || true
            kill "$(cat "$CL/helper.pid")" 2>/dev/null || true
        fi
        for d in "$CL"/node-*; do
            [ -d "$d" ] || continue
            if pid_alive "$d/server.pid"; then
                pid=$(cat "$d/server.pid")
                [ -p "$d/console" ] && printf 'quit\n' > "$d/console" 2>/dev/null || true
                for _ in $(seq 1 45); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
                kill -0 "$pid" 2>/dev/null && kill "$pid" 2>/dev/null || true
            fi
            rm -f "$d/server.pid" "$d/console"
        done
        rm -f "$CL/door.pid" "$CL/helper.pid"
        echo "play-cluster: stopped."
        exit 0 ;;
    --dry-run) DRY_RUN=1 ;;
    start) ;;
    *) echo "usage: $0 [start|stop|status|players|ctl CMD|--dry-run]" >&2; exit 2 ;;
esac

[ "$REGIONS" -ge 2 ] && [ "$REGIONS" -le 16 ] 2>/dev/null || fail "KNOX_CLUSTER_REGIONS must be 2..16 (got $REGIONS)"
if [ "$REGIONS" -gt 2 ] && [ -z "$GRID" ]; then
    fail "KNOX_CLUSTER_REGIONS=$REGIONS requires KNOX_CLUSTER_GRID (e.g. KNOX_CLUSTER_GRID='7400;6000' for 4 regions)"
fi
case "$HZ" in 10|20) ;; *) fail "KNOX_CLUSTER_TICK_HZ must be 10 or 20 (got $HZ)" ;; esac
for req in "$GAME/Java/projectzomboid.jar" "$JRE/bin/java" "$JDK/bin/javac" "$AGENT_SRC" "$FERRIC_CLI" "$PIN/libknox_ferric.dylib" "$DOOR_BIN" "$HANDOFF"; do
    [ -e "$req" ] || fail "missing: $req (run cargo build --release -p knox-frontdoor --features terminate)"
done

mkdir -p "$CL/mods" "$CL/classes" "$CL/stubs" "$SLOT_DIR"
mkdir -p "$CTL_DIR" && chmod 700 "$CTL_DIR"
[ "$FRESH" != 1 ] || rm -rf "$CL"/node-* "$SLOT_DIR"/* "$STATE_FILE"

# Build the shared knox-ferric redirect jar once for all region nodes.
rm -rf "$CL/classes"/* "$CL/stubs"/* "$CL/mods"/*
cp "$PIN/libknox_ferric.dylib" "$CL/mods/libknox_ferric.dylib"
"$JDK/bin/javac" --release 25 -nowarn -d "$CL/stubs" "$PIN"/stubs/*.java || fail "compile stubs failed"
"$JDK/bin/javac" --release 25 -nowarn -cp "$CL/stubs:$GAME/Java/projectzomboid.jar" -d "$CL/classes" "$PIN"/java/*.java || fail "compile knox-ferric java failed"
"$JDK/bin/jar" --create --file "$CL/mods/knox-ferric-redirect.jar" -C "$CL/classes" . || fail "jar failed"
cp "$AGENT_SRC" "$CL/libferric.dylib.tmp" && mv -f "$CL/libferric.dylib.tmp" "$CL/libferric.dylib"
if [ "$VOICE" = 1 ]; then
    VOICE_PIN="$ROOT/crates/knox-voice/playtest"
    (cd "$VOICE_PIN" && shasum -a 256 -c SHA256SUMS > /dev/null) || fail "voice pin SHA256SUMS failed"
    cp "$VOICE_PIN/libknox_voice.dylib" "$VOICE_PIN/knox-voice-bridge.jar" "$CL/mods/"
fi
"$FERRIC_CLI" hash "$CL/mods"/* > "$CL/mods.allow"

BACKENDS=()
HELPER_ARGS=(--serve "$HELPER_PORT" --ctl "$CTL_SOCK" --log "$CL/handoff.log")
for i in $(seq 0 $((REGIONS - 1))); do
    NP=$((BASE_NODE_PORT + i * 2))
    BACKENDS+=(--backend "127.0.0.1:$NP")
    WNAME="knoxcluster$i"
    HELPER_ARGS+=(--db "$i=$CL/node-$i/home/Zomboid/Saves/Multiplayer/$WNAME/players.db" --world "$i=$WNAME")
done

DOOR_ARGS=(
    --listen "127.0.0.1:$PORT"
    "${BACKENDS[@]}"
    --terminate
    --rule fixed:0
    --control "$CTL_SOCK"
    --slot-dir "$SLOT_DIR"
    --slot-first 1
    --state-file "$STATE_FILE"
    --switch-forget-zombies
    --border-helper "127.0.0.1:$HELPER_PORT"
    --border-start-on
    --border-prepare 6
    --border-cancel 10
    --border-hyst 3
    --border-dwell-ms 2000
    --border-at-once 2
    --border-holds-at-once 4
)
if [ -n "$GRID" ]; then
    DOOR_ARGS+=(--region-grid "$GRID")
else
    DOOR_ARGS+=(--border "$SPLIT_X" --border-rebalance)
fi

if [ "$DRY_RUN" = 1 ]; then
    echo "play-cluster: DRY-RUN OK"
    echo "  public_port=127.0.0.1:$PORT regions=$REGIONS hz=$HZ heap_per_node=$HEAP max_players_per_node=$MAX_PLAYERS voice=$VOICE"
    if [ -n "$GRID" ]; then echo "  topology=2D grid ($GRID)"; else echo "  topology=vertical split (x=$SPLIT_X)"; fi
    echo "  state_file=$STATE_FILE slot_dir=$SLOT_DIR control=$CTL_SOCK"
    echo "  mods.allow: $(wc -l < "$CL/mods.allow" | tr -d ' ') approved entries (jar compiled cleanly)"
    echo "  frontdoor: $DOOR_BIN ${DOOR_ARGS[*]}"
    exit 0
fi

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")

NODE_PIDS=()
DOOR_PID=""
HELPER_PID=""
LOCK_HELD=""
cleanup() {
    [ -z "$DOOR_PID" ] || kill "$DOOR_PID" 2>/dev/null || true
    [ -z "$HELPER_PID" ] || kill "$HELPER_PID" 2>/dev/null || true
    for i in $(seq 0 $((REGIONS - 1))); do
        d="$CL/node-$i"
        if [ -f "$d/server.pid" ]; then
            pid=$(cat "$d/server.pid")
            if kill -0 "$pid" 2>/dev/null; then
                [ -p "$d/console" ] && printf 'quit\n' > "$d/console" 2>/dev/null || true
                for _ in $(seq 1 45); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
                kill -0 "$pid" 2>/dev/null && kill "$pid" 2>/dev/null || true
            fi
            rm -f "$d/server.pid" "$d/console"
        fi
    done
    rm -f "$CL/door.pid" "$CL/helper.pid"
    if [ -n "$LOCK_HELD" ]; then
        rm -f "$PURPOSE_FILE"
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_HELD=""
    fi
    [ "$(meta "$HOME/Zomboid")" = "$REAL_ZOMBOID_BEFORE" ] || echo "play-cluster: WARNING: ~/Zomboid changed!" >&2
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

if [ -d "$(dirname "$LOCK_DIR")" ]; then
    . "$ROOT/lock_fair.sh"
    knox_waiter_on "play-cluster.sh port $PORT (${REGIONS} nodes)"
    waited=0
    until mkdir "$LOCK_DIR" 2>/dev/null; do
        [ $waited -lt 2400 ] || { knox_waiter_off; fail "timed out waiting for shared server lock"; }
        [ $waited -gt 0 ] || echo "play-cluster: waiting for shared server lock ..."
        sleep 1; waited=$((waited + 1))
    done
    knox_waiter_off
    LOCK_HELD=1
    printf 'check %s %s play-cluster.sh port %s (%s regions)\n' "$$" "$(date -u +%H:%M:%SZ)" "$PORT" "$REGIONS" > "$PURPOSE_FILE"
fi

if [ ! -s "$CL/admin-password.txt" ]; then
    (umask 077; openssl rand -hex 12 > "$CL/admin-password.txt")
fi
ADMINPW=$(cat "$CL/admin-password.txt")

# Launch all N region servers in parallel and wait for SERVER STARTED on each.
for i in $(seq 0 $((REGIONS - 1))); do
    NP=$((BASE_NODE_PORT + i * 2))
    D="$CL/node-$i"
    WNAME="knoxcluster$i"
    mkdir -p "$D/home/Zomboid/Server" "$D/logs" "$D/tmp"
    INI="$D/home/Zomboid/Server/$WNAME.ini"
    cat > "$INI" <<INI
Public=false
Open=true
UPnP=false
PauseEmpty=true
SteamVAC=false
DoLuaChecksum=false
Mods=
WorkshopItems=
Map=Muldraugh, KY
DefaultPort=$NP
UDPPort=$((NP + 1))
RCONPort=0
RCONPassword=
MaxPlayers=$MAX_PLAYERS
SpawnPoint=$SPAWN
INI
    rm -f "$D/console"; mkfifo "$D/console"
    eval "exec $((10 + i))<>\"$D/console\""
    : > "$D/logs/server.log"; : > "$D/logs/ferric.log"
    (
        cd "$GAME/Java" && \
        TMPDIR="$D/tmp" \
        KNOX_FERRIC_RESULTS="$D/logs/knox_ferric.results" KNOX_FERRIC_WARMUP=600 KNOX_FERRIC_TICKS=3000 \
        KNOX_FERRIC_LIVE_JSON="$D/logs/live.json" KNOX_FERRIC_NODE_NAME="node-$i" \
        KNOX_FERRIC_SESSION_TICKS=144000 \
        KNOX_FERRIC_SIM=0 KNOX_FERRIC_TAKEOVER=0 KNOX_FERRIC_MERGE_CELLS=0 KNOX_FERRIC_PROFILE=0 \
        KNOX_FERRIC_LOS_GRID=1 KNOX_FERRIC_ID_GUARD=1 KNOX_FERRIC_VEH_FILTER=1 KNOX_FERRIC_ANIMAL_FILTER=1 \
        KNOX_FERRIC_PACKER_FILTER=1 KNOX_FERRIC_AUTH_FILTER=1 KNOX_FERRIC_HANDOFF=1 KNOX_FERRIC_ENTITY_INDEX=1 \
        KNOX_FERRIC_TICK_HZ="$HZ" KNOX_FERRIC_HEADER_POOL=1 KNOX_FERRIC_CONN_CAP="$CAP" \
        KNOX_FERRIC_ZOMBIE_LIST_INDEX=1 KNOX_FERRIC_SOUND_FILTER=1 KNOX_FERRIC_NEAR_VEHICLE=1 \
        KNOX_FERRIC_NET_ZOMBIE_INDEX=1 KNOX_FERRIC_LOS_INDEX=1 KNOX_FERRIC_CHUNK_CACHE=1 KNOX_FERRIC_FAST_SAVE=1 \
        KNOX_FERRIC_PARALLEL_PACKER=1 KNOX_FERRIC_FAST_ZOMBIE_INGEST=1 \
        KNOX_FERRIC_WORLD_HORDE_BIN="$( [ -f "$ROOT/target/world.bin" ] && printf '%s' "$ROOT/target/world.bin" || true )" \
        KNOX_FERRIC_WORLD_HORDE_SAVE="$D/world_horde.knoxhorde" KNOX_FERRIC_WORLD_HORDE_ZOMBIES="${KNOX_CLUSTER_WORLD_HORDE_ZOMBIES:-1000000}" \
        KNOX_FERRIC_ADMISSION=1 KNOX_FERRIC_ADMISSION_SLOTS=16 KNOX_FERRIC_ADMISSION_MAX_SLOTS=32 \
        KNOX_FERRIC_SAVE_WAKE=1 KNOX_FERRIC_PLAYERDB_COMMIT=1 \
        KNOX_FERRIC_DOOR_SLOT=1 KNOX_FERRIC_DOOR_SLOT_DIR="$SLOT_DIR" \
        KNOX_VOICE="$VOICE" KNOX_VOICE_FACTS="$VOICE" KNOX_VOICE_WALLS_MB=1024 \
        exec "$JRE/bin/java" -Duser.home="$D/home" -Djava.awt.headless=true -Djava.library.path=. \
            --enable-native-access=ALL-UNNAMED --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
            -Dzomboid.steam=0 "-Xmx$HEAP" -XX:+UseZGC \
            "-agentpath:$CL/libferric.dylib=mods=$CL/mods,allow=$CL/mods.allow,log=$D/logs/ferric.log" \
            -classpath .:projectzomboid.jar \
            zombie.network.GameServer -servername "$WNAME" -adminpassword "$ADMINPW"
    ) < "$D/console" >> "$D/logs/server.log" 2>&1 &
    npid=$!
    echo "$npid" > "$D/server.pid"
    NODE_PIDS+=("$npid")
    echo "play-cluster: region node-$i started (pid $npid, port $NP)"
done

for i in $(seq 0 $((REGIONS - 1))); do
    D="$CL/node-$i"
    npid="${NODE_PIDS[$i]}"
    waited=0
    until grep -q 'SERVER STARTED' "$D/logs/server.log" 2>/dev/null; do
        kill -0 "$npid" 2>/dev/null || { tail -25 "$D/logs/server.log" >&2; fail "region node-$i exited before start"; }
        [ $waited -lt 300 ] || fail "region node-$i timed out starting"
        sleep 1; waited=$((waited + 1))
    done
    echo "play-cluster: region node-$i READY (${waited}s)"
done

# Launch handoff helper and frontdoor.
: > "$CL/handoff.log"; : > "$CL/frontdoor.log"
python3 -I "$HANDOFF" "${HELPER_ARGS[@]}" >> "$CL/handoff.log" 2>&1 &
HELPER_PID=$!
echo "$HELPER_PID" > "$CL/helper.pid"

"$DOOR_BIN" "${DOOR_ARGS[@]}" >> "$CL/frontdoor.log" 2>&1 &
DOOR_PID=$!
echo "$DOOR_PID" > "$CL/door.pid"

for _ in $(seq 1 30); do
    [ -S "$CTL_SOCK" ] && break
    kill -0 "$DOOR_PID" 2>/dev/null || { tail -25 "$CL/frontdoor.log" >&2; fail "frontdoor exited"; }
    sleep 0.2
done
[ -S "$CTL_SOCK" ] || fail "frontdoor control socket did not appear"

echo "play-cluster: CLUSTER READY on 127.0.0.1:$PORT ($REGIONS regions, $HZ Hz, voice=$VOICE)"
echo "play-cluster: join with any 42.22.2 -nosteam client on 127.0.0.1:$PORT. Press Ctrl+C or run './play-cluster.sh stop' to save & shut down."

while kill -0 "$DOOR_PID" 2>/dev/null; do
    sleep 2
done
