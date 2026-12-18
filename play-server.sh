#!/bin/bash
# play-server.sh — the stock Project Zomboid 42.22.2 dedicated server, with every Knox Server fix
# that has been checked against the stock code on the real server turned on, for playing on.
#
#   ./play-server.sh            start it (stays in the foreground; type server commands, `quit` saves and stops)
#   ./play-server.sh stop       save and stop a running one (sends `quit` to its console)
#   ./play-server.sh console CMD   send one console command (e.g. `players`, `save`)
#   ./play-server.sh status     is it up, who is on, and what the fixes report
#   KNOX_PLAY_STOCK=1 ./play-server.sh   the control: same server and world, every fix off
#   KNOX_PLAY_TICK_HZ=20 ./play-server.sh   EXPERIMENTAL: the server ticks at 20 Hz (wall 5)
#
# Join from a Project Zomboid 42.22.2 client started with -nosteam: Join -> server 127.0.0.1,
# port 27441 (KNOX_PLAY_PORT). There is no server password, but the join dialog needs an account
# name and password: the first join with a name creates that account with the password typed, and
# later joins with that name need the same password.
#
# The fixes (all in knox-ferric, docs/MMO.md; each checked against the stock code on this server):
#   wall 0   updateLOS scans only the objects near each player (LOS grid)    0 violations in 87.1 M checks
#   wall 0b  isVehicleBetween tests only nearby vehicles                     0 of 204,158 calls differed
#   wall 0c  each animal's updateLOS walks only nearby zombies               verify run: 0 differed
#   wall 0e  each connection's zombie updates walk only its relevant zombies verify run: 0 missed
#   wall 0f  zombie ownership walks only each zombie's candidate connections 0 misses in 109.6 M checks
#   wall 4   network IDs never land on a live object                         0 of 63 aimed allocations
#   hand-off one-call snapshot reads for the LOS grid and animal filter     0 of 4,297,306 elements differed
#   wall 0g  constant-time ECS entity removal (KNOX_PLAY_ENTITY_INDEX=1)    0 of 48,199 removals differed
#   wall 3   up to 1,023 players (KNOX_PLAY_CONN_CAP=1024; stock 254)       300 load-client players in at once
#   wall 0h  per-thread bit-header pools for chunk saves and downloads      same bytes as stock (HeaderPoolCheck)
#   wall 0i  zombie-list contains answered from a checked position          0 of 7,625,620 differed (500 players)
#   wall 0j  vehicle sounds: only sounding vehicles asked, per connection   0 of 1,267,197 differed (500 players)
#   wall 0k  near-vehicle check asks only vehicles in nearby grid cells     0 of 1,254,878 differed (500 players)
#   wall 0l  NetworkZombieList lookup answered by identity cache            verified (NetZombieIndexCheck)
#   wall 0m  ServerLOS.isCouldSee indexed by player instead of linear scan  verified (LosIndexCheck)
#   wall 0n  same-tick serialized chunk download cache                      verified (ChunkCacheCheck)
#   admit    adaptive concurrency join admission queue (16..32 slots)       verified (AdmissionCheck)
#   save     instant player-save wake (SaveWake) + SQLite read-lock commit  verified (SaveWakeCheck)
# Optional:
#   KNOX_PLAY_VOICE=1         enable Knox acoustic voice (whole-map walls, live doors, listener tables)
#   KNOX_PLAY_TICK_HZ=20      run server at 20 Hz (wall 5)
#   ./play-server.sh --dry-run  validate pinned build, compile jar, and print config without launching
# MaxPlayers is KNOX_PLAY_MAX_PLAYERS (default 500), rewritten into the ini at every start. No real
# game client has yet played on it with more than 255 others on.
# Off by default: the 20 Hz tick (wall 5, KNOX_PLAY_TICK_HZ=20). With 64 load-client players and
# every fix, it held its 50 ms period (p99 55.7 ms, world clock within 1.3% of 10 Hz), but no real
# game client has played on it yet.
#
# Results: knox-ferric writes sandbox/play/logs/knox_ferric.results after the first 3,600 ticks, and
# again at shutdown to knox_ferric.results.exit, over the whole session (up to KNOX_PLAY_SESSION_TICKS,
# default 144,000 = 4 h at 10 Hz). Its with_players_* lines are the tick times while anyone was on.
#
# Safety: holds ~/knox-acoustics-rebuild/verify/sandbox/.server-lock for as long as it runs, with
# a `check` purpose line (no timing runs start while players are on). -Duser.home is
# sandbox/play/home, so ~/Zomboid is never touched (checked before and after). Pinned agent
# (sandbox/pinned-agent-abi4) and a pinned mod build (sandbox/play/pinned, PINNED.txt). Kills only
# the server it started. The world persists in sandbox/play/home between starts
# (KNOX_PLAY_FRESH=1 starts a new one).

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

PORT="${KNOX_PLAY_PORT:-27441}"
HEAP="${KNOX_PLAY_HEAP:-16384m}"   # the probe world's live heap was ~9.5 GiB after GC at 254 and at 300 players
MAX_PLAYERS="${KNOX_PLAY_MAX_PLAYERS:-500}"
CAP="${KNOX_PLAY_CONN_CAP:-1024}"   # connection slots (wall 3); stock 255
ENTITY="${KNOX_PLAY_ENTITY_INDEX:-1}"
ADMISSION="${KNOX_PLAY_ADMISSION:-1}"
ADMISSION_SLOTS="${KNOX_PLAY_ADMISSION_SLOTS:-16}"
ADMISSION_MAX_SLOTS="${KNOX_PLAY_ADMISSION_MAX_SLOTS:-32}"
CHUNK_CACHE="${KNOX_PLAY_CHUNK_CACHE:-1}"
VOICE="${KNOX_PLAY_VOICE:-0}"
WORLD_HORDE="${KNOX_PLAY_WORLD_HORDE:-1}"      # map-wide 1M-zombie Kentucky knox-horde migration bridge (0: off)
WORLD_HORDE_ZOMBIES="${KNOX_PLAY_WORLD_HORDE_ZOMBIES:-1000000}"
STEAM="${KNOX_PLAY_STEAM:-0}"                  # 1: enable Steam Workshop downloads & Steam relay; 0: -nosteam
MODS_LIST="${KNOX_PLAY_MODS:-}"                # semicolon-separated PZ Mods= list (e.g. "ModA;ModB")
WORKSHOP_ITEMS="${KNOX_PLAY_WORKSHOP_ITEMS:-}" # semicolon-separated Steam Workshop IDs (e.g. "2169435993;2392709985")
MAP_LIST="${KNOX_PLAY_MAP:-Muldraugh, KY}"     # semicolon-separated Map= list (custom map mods first)
HZ="${KNOX_PLAY_TICK_HZ:-10}"       # 10 = stock; 20 is experimental (wall 5)
SESSION_TICKS="${KNOX_PLAY_SESSION_TICKS:-144000}"   # ticks measured for the results at shutdown (4 h at 10 Hz; ~40 MB)
KZ="${KNOX_PLAY_KNOX_ZOMBIES:-0}"            # B2: N Knox-authoritative zombies around the first player (0: off)
KZ_PORT="${KNOX_PLAY_KNOX_ZOMBIE_PORT:-27443}" # their UDP snapshots (knox-client listens to this)
KZ_BREACH="${KNOX_PLAY_KNOX_BREACH_SYNC:-1}"  # 1: doors/windows Knox's zombies break are broken in the game too (0: the control)
SPAWN="${KNOX_PLAY_SPAWN_POINT:-}"   # x,y,z: the ini's SpawnPoint (where a NEW character spawns; an existing one loads where it was saved)
STOCK="${KNOX_PLAY_STOCK:-0}"        # 1: every fix off (the control: the same server and world, stock code)
FIX=1; [ "$STOCK" != 1 ] || { FIX=0; ENTITY=0; ADMISSION=0; CHUNK_CACHE=0; CAP=255; }
[ "$CAP" -ge 255 ] && [ "$CAP" -le 8191 ] 2>/dev/null || { echo "KNOX_PLAY_CONN_CAP must be 255..8191 (got $CAP)" >&2; exit 2; }
[ "$MAX_PLAYERS" -ge 1 ] && [ "$MAX_PLAYERS" -lt "$CAP" ] 2>/dev/null || { echo "KNOX_PLAY_MAX_PLAYERS must be 1..$((CAP - 1)) (got $MAX_PLAYERS; stock caps it at 254)" >&2; exit 2; }
NAME="knoxplay"

GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
JDK="${KNOX_PLAY_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"   # javac 25 for the knox-ferric jar (read only)
SB="$ROOT/sandbox"
P="$SB/play"
HOMEDIR="$P/home"
MODS="$P/mods"
LOGDIR="$P/logs"
PIN="${KNOX_PLAY_PIN:-$P/pinned}"   # KNOX_PLAY_PIN: another pinned build folder (same layout: libknox_ferric.dylib, java/, stubs/)
AGENT_SRC="$SB/pinned-agent-abi4/libferric.dylib"
FERRIC_CLI="$SB/pinned-agent-abi4/ferric"
LOCK_DIR="$HOME/knox-acoustics-rebuild/verify/sandbox/.server-lock"
PURPOSE_FILE="${KNOX_PROBE_PURPOSE_FILE:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/server-lock-purpose.txt}"
FIFO="$P/console"
PIDFILE="$P/server.pid"
LOG="$LOGDIR/server.log"
RESULTS="$LOGDIR/knox_ferric.results"

running() { [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; }

case "${1:-start}" in
    console)
        shift
        running || { echo "play-server: not running" >&2; exit 1; }
        printf '%s\n' "$*" > "$FIFO"
        exit 0 ;;
    stop)
        running || { echo "play-server: not running"; exit 0; }
        pid=$(cat "$PIDFILE")
        printf 'quit\n' > "$FIFO"
        for _ in $(seq 1 90); do
            kill -0 "$pid" 2>/dev/null || {
                echo "play-server: stopped (world saved)"
                [ -f "$RESULTS.exit" ] && { echo "session results ($RESULTS.exit):"; grep -E "^(with_players_[a-z0-9_]+|server_ticks_measured)=" "$RESULTS.exit" || true; }
                exit 0
            }
            sleep 1
        done
        echo "play-server: still running after 90 s; its foreground script will kill it on exit, or: kill $pid" >&2
        exit 1 ;;
    status)
        if running; then echo "play-server: running, pid $(cat "$PIDFILE"), port $PORT"; else echo "play-server: not running"; fi
        [ -f "$LOG" ] && { grep -E "fully connected|connection lost|disconnected|kicked|access denied" "$LOG" | tail -8 || true; }
        [ -f "$RESULTS" ] && { echo "fix counters (written after the first 3,600 ticks: 6 minutes at 10 Hz, 3 at 20 Hz):";
            grep -E "^(tick_gate_hz|tick_gate_period_sets|tick_gate_game_ms_per_real_s|tick_gate_init_failed_at|los_grid_fallbacks|los_grid_other_thread|veh_fallbacks|animal_fallbacks|animal_errors|packer_fallbacks|packer_thrown|auth_fallbacks|auth_thrown|entity_index_live|entity_index_stock_path|entity_index_stale|entity_index_missing|id_errors|handoff_fallbacks|header_pool_java_on|header_pool_own_stack_share|header_pool_init_failed_at|conn_cap|conn_max_in_use|conn_refused|zombie_list_index_java_on|sound_filter_java_on|near_vehicle_java_on|net_zombie_index_java_on|los_index_java_on|chunk_cache_java_on|chunk_cache_hits|chunk_cache_misses|chunk_cache_bytes_saved|admission_java_on|admission_admitted|admission_waited|save_wake_java_on|playerdb_commit_on|scan_fixes_init_failed_at)=" "$RESULTS" || true; }
        [ -f "$RESULTS.exit" ] && { echo "session results, written at the last shutdown ($RESULTS.exit):";
            grep -E "^(with_players_[a-z0-9_]+|server_ticks_measured|zombie_list_index_calls|sound_filter_calls|near_vehicle_calls|net_zombie_index_calls|los_index_calls|chunk_cache_hits|chunk_cache_misses|chunk_cache_bytes_saved|admission_admitted|header_pool_[a-z_]*reused[a-z_]*)=" "$RESULTS.exit" || true; }
        exit 0 ;;
    --dry-run) DRY_RUN=1 ;;
    start) DRY_RUN=0 ;;
    *) echo "usage: $0 [start|stop|status|console CMD|--dry-run]" >&2; exit 2 ;;
esac

fail() { printf '\nplay-server: FAILED: %s\n' "$*" >&2; exit 1; }
running && fail "already running (pid $(cat "$PIDFILE")); ./play-server.sh stop first"
for req in "$GAME/Java/projectzomboid.jar" "$JRE/bin/java" "$JDK/bin/javac" "$AGENT_SRC" "$FERRIC_CLI" "$PIN/libknox_ferric.dylib"; do
    [ -e "$req" ] || fail "missing: $req"
done
case "$HZ" in 10|20) ;; *) fail "KNOX_PLAY_TICK_HZ must be 10 or 20, the two rates measured on this server (got $HZ)" ;; esac
case "$PORT" in 26261|26262|26273|26274|26281|26282|27421|27422|27500) fail "port $PORT is reserved for other sessions' servers" ;; esac

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")

mkdir -p "$HOMEDIR/Zomboid/Server" "$MODS" "$LOGDIR" "$P/tmp"
[ "${KNOX_PLAY_FRESH:-0}" != 1 ] || rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db"

# The pinned mod build, its Java classes (compiled from the pinned sources), the agent copy.
cp "$PIN/libknox_ferric.dylib" "$MODS/libknox_ferric.dylib"
rm -rf "$P/classes" && mkdir -p "$P/classes"
# Compile-only stand-ins for package-private game types (pinned/stubs; never put in the jar).
rm -rf "$P/stubs" && mkdir -p "$P/stubs"
"$JDK/bin/javac" --release 25 -nowarn -d "$P/stubs" "$PIN"/stubs/*.java || fail "the pinned compile stubs did not compile"
"$JDK/bin/javac" --release 25 -nowarn -cp "$P/stubs:$GAME/Java/projectzomboid.jar" -d "$P/classes" "$PIN"/java/*.java \
    || fail "the pinned knox-ferric Java classes did not compile"
"$JDK/bin/jar" --create --file "$MODS/knox-ferric-redirect.jar" -C "$P/classes" . || fail "jar"
cp "$AGENT_SRC" "$P/libferric.dylib.tmp" && mv -f "$P/libferric.dylib.tmp" "$P/libferric.dylib"
# Other sessions' ferric mods (KNOX_PLAY_EXTRA_MODS=file[:file...], e.g. knox-voice's dylib and jar),
# for this start only: anything else an earlier start left in the mods folder is removed first.
for f in "$MODS"/*; do
    case "$(basename "$f")" in libknox_ferric.dylib|knox-ferric-redirect.jar) ;; *) rm -f "$f" ;; esac
done
if [ "$VOICE" = 1 ]; then
    VOICE_PIN="$ROOT/crates/knox-voice/playtest"
    (cd "$VOICE_PIN" && shasum -a 256 -c SHA256SUMS > /dev/null) || fail "KNOX_PLAY_VOICE=1: $VOICE_PIN failed SHA256SUMS"
    KNOX_PLAY_EXTRA_MODS="${KNOX_PLAY_EXTRA_MODS:+$KNOX_PLAY_EXTRA_MODS:}$VOICE_PIN/libknox_voice.dylib:$VOICE_PIN/knox-voice-bridge.jar"
    export KNOX_VOICE=1 KNOX_VOICE_FACTS=1 KNOX_VOICE_WALLS_MB="${KNOX_VOICE_WALLS_MB:-1024}" KNOX_VOICE_RESULTS="$LOGDIR/knox_voice.results"
fi
if [ -n "${KNOX_PLAY_EXTRA_MODS:-}" ]; then
    IFS=: read -ra EXTRA_MODS <<< "$KNOX_PLAY_EXTRA_MODS"
    for f in "${EXTRA_MODS[@]}"; do
        [ -f "$f" ] || fail "KNOX_PLAY_EXTRA_MODS: not a file: $f"
        cp "$f" "$MODS/" || fail "could not copy $f"
        echo "play-server: extra mod $(basename "$f") sha256 $(shasum -a 256 "$f" | cut -c1-16)"
    done
fi
"$FERRIC_CLI" hash "$MODS"/* > "$P/mods.allow"

# Admin password: made once, kept in a private file.
if [ ! -s "$P/admin-password.txt" ]; then
    (umask 077; openssl rand -hex 12 > "$P/admin-password.txt")
fi
ADMINPW=$(cat "$P/admin-password.txt")

INI="$HOMEDIR/Zomboid/Server/$NAME.ini"
if [ ! -f "$INI" ]; then
    cat > "$INI" <<INI
Public=false
Open=true
UPnP=false
PauseEmpty=true
SteamVAC=false
DoLuaChecksum=false
Mods=$MODS_LIST
WorkshopItems=$WORKSHOP_ITEMS
Map=$MAP_LIST
DefaultPort=$PORT
UDPPort=$((PORT + 1))
RCONPort=0
RCONPassword=
MaxPlayers=$MAX_PLAYERS
INI
else
    sed -i '' -e "s/^DefaultPort=.*/DefaultPort=$PORT/" -e "s/^UDPPort=.*/UDPPort=$((PORT + 1))/" -e "s/^MaxPlayers=.*/MaxPlayers=$MAX_PLAYERS/" "$INI"
    [ -z "$MODS_LIST" ] || sed -i '' -e "s|^Mods=.*|Mods=$MODS_LIST|" "$INI"
    [ -z "$WORKSHOP_ITEMS" ] || sed -i '' -e "s|^WorkshopItems=.*|WorkshopItems=$WORKSHOP_ITEMS|" "$INI"
    [ "$MAP_LIST" = "Muldraugh, KY" ] || sed -i '' -e "s|^Map=.*|Map=$MAP_LIST|" "$INI"
fi
sed -i '' -e '/^SpawnPoint=/d' "$INI"   # never a stale one from an earlier run
case "$SPAWN" in
    "") ;;
    *[!0-9,]*|*,*,*,*) fail "KNOX_PLAY_SPAWN_POINT must be x,y,z (got $SPAWN)" ;;
    # The server writes the ini without a last newline: without one here the line is glued onto the
    # last option and ignored (2026-11-30: "ChatMessageSlowModeTime=3SpawnPoint=10721,10630,0").
    *,*,*) [ -z "$(tail -c 1 "$INI")" ] || echo >> "$INI"; echo "SpawnPoint=$SPAWN" >> "$INI" ;;
    *) fail "KNOX_PLAY_SPAWN_POINT must be x,y,z (got $SPAWN)" ;;
esac

SERVER_PID=""
LOCK_HELD=""
TAIL_PID=""
cleanup() {
    [ -z "$TAIL_PID" ] || kill "$TAIL_PID" 2>/dev/null || true
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        echo "play-server: asking the server to save and quit ..."
        { printf 'quit\n' >&3; } 2>/dev/null || true
        for _ in $(seq 1 60); do kill -0 "$SERVER_PID" 2>/dev/null || break; sleep 1; done
        kill "$SERVER_PID" 2>/dev/null || true
        sleep 2
        kill -9 "$SERVER_PID" 2>/dev/null || true
    fi
    rm -f "$PIDFILE" "$FIFO"
    if [ -n "$LOCK_HELD" ]; then
        rm -f "$PURPOSE_FILE"
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_HELD=""
    fi
    [ "$(meta "$HOME/Zomboid")" = "$REAL_ZOMBOID_BEFORE" ] || echo "play-server: WARNING: ~/Zomboid changed while it ran" >&2
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

FIXES="LOS grid (0), vehicle filter (0b), animal filter (0c), zombie packer filter (0e), ownership filter (0f), network ID guard (4), hand-off"
[ "$ENTITY" != 1 ] || FIXES="$FIXES, entity index (0g)"
FIXES="$FIXES, bit-header pools (0h), zombie-list index (0i), vehicle-sound filter (0j), near-vehicle grid (0k), net-zombie index (0l), LOS index (0m)"
[ "$CHUNK_CACHE" != 1 ] || FIXES="$FIXES, same-tick chunk cache (0n)"
FIXES="$FIXES, parallel SaveAll (0o), parallel Wire-Arena zombie packer (0p), zero-alloc zombie ingest (0q)"
[ "$ADMISSION" != 1 ] || FIXES="$FIXES, adaptive admission queue ($ADMISSION_SLOTS..$ADMISSION_MAX_SLOTS)"
FIXES="$FIXES, save wake + players.db commit, $CAP connection slots (3; MaxPlayers $MAX_PLAYERS)"
[ "$VOICE" != 1 ] || FIXES="$FIXES, Knox acoustic voice"
[ "$FIX" = 1 ] || FIXES="NONE (KNOX_PLAY_STOCK=1: the stock server, knox-ferric only observing)"
[ "$HZ" = 10 ] || FIXES="$FIXES; tick rate $HZ Hz (wall 5)"
[ "$KZ" = 0 ] || FIXES="$FIXES; $KZ Knox zombies on UDP $KZ_PORT with the real map's walls, breach sync $KZ_BREACH, scripted knockdown every ${KZ_HIT} s (0: none) (B2, EXPERIMENTAL; clients need knox-client)"

if [ "${DRY_RUN:-0}" = 1 ]; then
    echo "play-server: DRY-RUN OK"
    echo "  port=$PORT max_players=$MAX_PLAYERS conn_cap=$CAP heap=$HEAP hz=$HZ voice=$VOICE"
    echo "  fixes: $FIXES"
    echo "  mods.allow: $(wc -l < "$P/mods.allow" | tr -d ' ') approved entries (jar compiled cleanly)"
    exit 0
fi

if [ -d "$(dirname "$LOCK_DIR")" ]; then
    . "$ROOT/lock_fair.sh"   # decision 37: this waiter is listed, and the poll is 1 s
    knox_waiter_on "play-server.sh port $PORT"
    waited=0
    until mkdir "$LOCK_DIR" 2>/dev/null; do
        [ $waited -lt 2400 ] || { knox_waiter_off; fail "timed out waiting 40 min for the shared server lock ($LOCK_DIR)"; }
        [ $waited -gt 0 ] || echo "play-server: waiting for the shared server lock (another session's server is running) ..."
        sleep 1; waited=$((waited + 1))
    done
    knox_waiter_off
    LOCK_HELD=1
    printf 'check %s %s play-server.sh port %s (players on; no timing runs)\n' "$$" "$(date -u +%H:%M:%SZ)" "$PORT" > "$PURPOSE_FILE"
fi

FIXES="LOS grid (0), vehicle filter (0b), animal filter (0c), zombie packer filter (0e), ownership filter (0f), network ID guard (4), hand-off"
[ "$ENTITY" != 1 ] || FIXES="$FIXES, entity index (0g)"
FIXES="$FIXES, bit-header pools (0h), zombie-list index (0i), vehicle-sound filter (0j), near-vehicle grid (0k), $CAP connection slots (3; MaxPlayers $MAX_PLAYERS)"
[ "$FIX" = 1 ] || FIXES="NONE (KNOX_PLAY_STOCK=1: the stock server, knox-ferric only observing)"
[ "$HZ" = 10 ] || FIXES="$FIXES; tick rate $HZ Hz (EXPERIMENTAL, wall 5)"
[ "$KZ" = 0 ] || FIXES="$FIXES; $KZ Knox zombies on UDP $KZ_PORT with the real map's walls, breach sync $KZ_BREACH, scripted knockdown every ${KZ_HIT} s (0: none) (B2, EXPERIMENTAL; clients need knox-client)"

rm -f "$FIFO"; mkfifo "$FIFO"
exec 3<>"$FIFO"     # held open, so the server's console never sees end-of-file
: > "$LOG"; : > "$LOGDIR/ferric.log"; rm -f "$RESULTS" "$RESULTS.exit" "$LOGDIR/knox_zombies.log"
(
    cd "$GAME/Java" && \
    TMPDIR="$P/tmp" KNOX_FERRIC_RESULTS="$RESULTS" KNOX_FERRIC_WARMUP=600 KNOX_FERRIC_TICKS=3000 \
    KNOX_FERRIC_LIVE_JSON="$LOGDIR/live.json" KNOX_FERRIC_NODE_NAME="$NAME" \
    KNOX_FERRIC_SESSION_TICKS="$SESSION_TICKS" \
    KNOX_FERRIC_KNOX_ZOMBIES="$KZ" KNOX_FERRIC_KNOX_ZOMBIE_PORT="$KZ_PORT" KNOX_FERRIC_KNOX_ZOMBIE_LOG="$LOGDIR/knox_zombies.log" \
    KNOX_FERRIC_KNOX_BREACH_SYNC="$KZ_BREACH" \
    KNOX_FERRIC_KNOX_MAP_DIR="$GAME/Java/media/maps/Muldraugh, KY" KNOX_FERRIC_KNOX_TILE_DIR="$GAME/Java/media/tile_definitions" \
    KNOX_FERRIC_SIM=0 KNOX_FERRIC_TAKEOVER=0 KNOX_FERRIC_MERGE_CELLS=0 KNOX_FERRIC_PROFILE=0 \
    KNOX_FERRIC_LOS_GRID=$FIX KNOX_FERRIC_ID_GUARD=$FIX KNOX_FERRIC_VEH_FILTER=$FIX KNOX_FERRIC_ANIMAL_FILTER=$FIX \
    KNOX_FERRIC_PACKER_FILTER=$FIX KNOX_FERRIC_AUTH_FILTER=$FIX KNOX_FERRIC_HANDOFF=$FIX KNOX_FERRIC_ENTITY_INDEX="$ENTITY" KNOX_FERRIC_TICK_HZ="$HZ" \
    KNOX_FERRIC_HEADER_POOL=$FIX KNOX_FERRIC_CONN_CAP="$CAP" \
    KNOX_FERRIC_ZOMBIE_LIST_INDEX=$FIX KNOX_FERRIC_SOUND_FILTER=$FIX KNOX_FERRIC_NEAR_VEHICLE=$FIX \
    KNOX_FERRIC_NET_ZOMBIE_INDEX=$FIX KNOX_FERRIC_LOS_INDEX=$FIX \
    KNOX_FERRIC_CHUNK_CACHE="$CHUNK_CACHE" KNOX_FERRIC_FAST_SAVE="$FIX" \
    KNOX_FERRIC_PARALLEL_PACKER="$FIX" KNOX_FERRIC_FAST_ZOMBIE_INGEST="$FIX" \
    KNOX_FERRIC_WORLD_HORDE_BIN="$( [ "$WORLD_HORDE" = 1 ] && [ "$FIX" = 1 ] && [ -f "$ROOT/target/world.bin" ] && printf '%s' "$ROOT/target/world.bin" || true )" \
    KNOX_FERRIC_WORLD_HORDE_SAVE="$P/world_horde.knoxhorde" KNOX_FERRIC_WORLD_HORDE_ZOMBIES="$WORLD_HORDE_ZOMBIES" \
    KNOX_FERRIC_ADMISSION="$ADMISSION" KNOX_FERRIC_ADMISSION_SLOTS="$ADMISSION_SLOTS" KNOX_FERRIC_ADMISSION_MAX_SLOTS="$ADMISSION_MAX_SLOTS" \
    KNOX_FERRIC_SAVE_WAKE=$FIX KNOX_FERRIC_PLAYERDB_COMMIT=$FIX \
    exec "$JRE/bin/java" -Duser.home="$HOMEDIR" -Djava.awt.headless=true -Djava.library.path=. \
        --enable-native-access=ALL-UNNAMED --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
        -Dzomboid.steam="$STEAM" "-Xmx$HEAP" -XX:+UseZGC \
        "-agentpath:$P/libferric.dylib=mods=$MODS,allow=$P/mods.allow,log=$LOGDIR/ferric.log" \
        -classpath .:projectzomboid.jar \
        zombie.network.GameServer -servername "$NAME" -adminpassword "$ADMINPW"
) < "$FIFO" >> "$LOG" 2>&1 &
SERVER_PID=$!
echo "$SERVER_PID" > "$PIDFILE"

echo "play-server: Project Zomboid 42.22.2 dedicated server '$NAME', pid $SERVER_PID, starting ..."
echo "play-server: fixes on: $FIXES"
echo "play-server: agent $(shasum -a 256 "$P/libferric.dylib" | cut -c1-16), mod $(shasum -a 256 "$MODS/libknox_ferric.dylib" | cut -c1-16), log $LOG"
waited=0
until grep -q 'SERVER STARTED' "$LOG" 2>/dev/null; do
    kill -0 "$SERVER_PID" 2>/dev/null || { tail -30 "$LOG" >&2; fail "the server exited before it started"; }
    [ $waited -lt 300 ] || fail "the server did not start in 300 s"
    sleep 1; waited=$((waited + 1))
done
grep -q "knox-ferric initialized" "$LOGDIR/ferric.log" 2>/dev/null || fail "knox-ferric did not load (see $LOGDIR/ferric.log)"
if [ "$HZ" != 10 ] && grep -E "stays at 10 Hz|tick gate off" "$LOGDIR/ferric.log" >&2; then
    fail "KNOX_PLAY_TICK_HZ=$HZ was asked for, but the tick gate is not in place (above)"
fi
grep -E "not registered|init failed|refused" "$LOGDIR/ferric.log" >&2 && echo "play-server: WARNING: some knox-ferric hooks are not in place (above); those fixes are off" >&2 || true
echo "play-server: READY after ${waited}s. Join 127.0.0.1 port $PORT (client started with -nosteam; any account name and password: the first join creates the account)."
echo "play-server: admin password in $P/admin-password.txt. Type server commands here; 'quit' saves and stops."

if [ -t 0 ]; then
    tail -n 0 -f "$LOG" & TAIL_PID=$!
    while kill -0 "$SERVER_PID" 2>/dev/null; do
        if IFS= read -r -t 1 line; then printf '%s\n' "$line" >&3; fi
    done
else
    while kill -0 "$SERVER_PID" 2>/dev/null; do sleep 2; done
fi
SERVER_PID=""
echo "play-server: the server has stopped."
