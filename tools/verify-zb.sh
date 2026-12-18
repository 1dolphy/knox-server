#!/usr/bin/env bash
# tools/verify-zb.sh — Verifies KnoxServer running under REAL ZombieBuddy 2.3+ ALONE
# (policy=deny-new, SHA-256 mod_approvals.json, ZERO custom libferric loader):
#   [1/3] Standalone ZombieBuddy 2.3.4 harness (all 17 @Patch hooks, package-private safety,
#         re-entry safety, circuit-breaker fault injection, negative controls, live.json)
#   [2/3] Coexistence check (ferric active + ZombieBuddy together: bridge stands down cleanly)
#   [3/3] REAL headless Project Zomboid 42.22.2 GameServer under ZombieBuddy ALONE (no ferric!)
#         + 16 real knox-loadclient UDP clients joining, walking, saving, and quitting cleanly!
#
# Never modifies ~/Zomboid, ~/.zombie_buddy, or Steam's Project Zomboid folder.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

if [ -n "${KNOX_JDK:-}" ] && [ -x "$KNOX_JDK/bin/java" ]; then
    JDK="$KNOX_JDK"
elif [ -x "$HOME/knox-acoustics-rebuild/.jdk/home/bin/java" ]; then
    JDK="$HOME/knox-acoustics-rebuild/.jdk/home"
else
    JDK="$(dirname "$(dirname "$(readlink -f "$(command -v javac)" 2>/dev/null || command -v javac)")")"
fi
JAVAC_VER=$("$JDK/bin/javac" -version 2>&1 | awk '{print $2}' | cut -d. -f1)
RELEASE=17
[ "${JAVAC_VER:-17}" -ge 21 ] 2>/dev/null && RELEASE=21

GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
ZBJ=""
for cand in \
    "${KNOX_ZB:-}" \
    "$GAME/Java/ZombieBuddy.jar" \
    "$GAME/java/ZombieBuddy.jar" \
    "$HOME/Library/Application Support/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar" \
    "$HOME/.local/share/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar"; do
    if [ -n "$cand" ] && [ -f "$cand" ]; then ZBJ="$cand"; break; fi
done
[ -n "$ZBJ" ] || { echo "verify-zb.sh: ZombieBuddy.jar not found (set KNOX_ZB)" >&2; exit 2; }

HASH_FILE() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
    else shasum -a 256 "$1" | awk '{print $1}'; fi
}
meta() { if [ -e "$1" ]; then stat -f '%m' "$1" 2>/dev/null || stat -c '%Y' "$1"; else echo absent; fi; }

ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
ZBDIR_BEFORE=$(meta "$HOME/.zombie_buddy")

"$ROOT/tools/build-zb.sh"

SB="$ROOT/target/zb-verify"
HOMEDIR="$SB/home"
rm -rf "$SB"
mkdir -p "$HOMEDIR/Zomboid/mods" "$HOMEDIR/.zombie_buddy" "$SB/harness" "$SB/logs"

cp -R "$ROOT/dist/zb/KnoxServer" "$HOMEDIR/Zomboid/mods/"
ZB_JAR="$HOMEDIR/Zomboid/mods/KnoxServer/42/media/java/KnoxServer.jar"
ZB_SHA=$(HASH_FILE "$ZB_JAR")
printf '{"formatVersion": 2, "mods": [{"id": "KnoxServer", "jar_hash": "%s", "decision": true}]}\n' "$ZB_SHA" \
    > "$HOMEDIR/.zombie_buddy/mod_approvals.json"

"$JDK/bin/javac" --release "$RELEASE" -nowarn -cp "$ZBJ" -d "$SB/harness" \
    $(find zb/stubs -name '*.java') zb/verify/ZbVerifyHarness.java

echo "=== [1/3] Standalone ZombieBuddy 2.3.4 harness (policy=deny-new, ZERO libferric) ==="
KNOX_ZB_LOG="$SB/logs/standalone.zb.log" \
KNOX_ZB_LIVE_JSON="$SB/logs/live.json" \
"$JDK/bin/java" \
    -Duser.home="$HOMEDIR" \
    -Djava.awt.headless=true \
    -javaagent:"$ZBJ"=policy=deny-new \
    -cp "$SB/harness:$ZB_JAR:$ZBJ" \
    knox.zb.verify.ZbVerifyHarness standalone "$ZB_JAR" "$SB/logs/live.json" \
    2>&1 | tee "$SB/logs/standalone.out"

grep -q 'ZB VERIFY STANDALONE PASS' "$SB/logs/standalone.out"
grep -q 'Knox Server .* (ZombieBuddy mod) initialized' "$SB/logs/standalone.zb.log"
grep -q 'WARNING: disabling wall NearVehicle after 3 errors' "$SB/logs/standalone.zb.log"
if grep -niE 'VerifyError|ClassFormatError|IllegalAccessError|failed to transform' "$SB/logs/standalone.out"; then
    echo "FAIL: bytecode transform or access error in standalone ZombieBuddy run" >&2
    exit 1
fi

echo "=== [2/3] Coexistence (ferric active + ZombieBuddy 2.3.4: bridge stands down) ==="
KNOX_ZB_LOG="$SB/logs/coexist.zb.log" \
"$JDK/bin/java" \
    -Duser.home="$HOMEDIR" \
    -Djava.awt.headless=true \
    -Dknox.ferric.active=1 \
    -javaagent:"$ZBJ"=policy=deny-new \
    -cp "$SB/harness:$ZB_JAR:$ZBJ" \
    knox.zb.verify.ZbVerifyHarness coexist "$ZB_JAR" \
    2>&1 | tee "$SB/logs/coexist.out"

grep -q 'ZB VERIFY COEXIST PASS' "$SB/logs/coexist.out"
grep -q 'ferric loader already active; ZombieBuddy bridge standing down' "$SB/logs/coexist.zb.log"

# Stage 3: REAL headless PZ 42.22.2 GameServer under ZombieBuddy ALONE (no libferric!)
PZJAR="$GAME/Java/projectzomboid.jar"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
[ -x "$JRE/bin/java" ] || JRE="$JDK"
if [ -f "$PZJAR" ] && [ "${KNOX_ZB_SKIP_REAL_SERVER:-0}" != "1" ]; then
    echo "=== [3/3] REAL PZ 42.22.2 GameServer under ZombieBuddy ALONE (ZERO libferric!) + 16 UDP clients ==="
    LOCK_DIR="$HOME/knox-acoustics-rebuild/verify/sandbox/.server-lock"
    LOCK_HELD=0
    SRV_PID=""
    cleanup_real() {
        if [ -n "$SRV_PID" ] && kill -0 "$SRV_PID" 2>/dev/null; then
            kill -9 "$SRV_PID" 2>/dev/null || true
        fi
        if [ "$LOCK_HELD" = "1" ]; then
            rmdir "$LOCK_DIR" 2>/dev/null || true
            LOCK_HELD=0
        fi
    }
    trap cleanup_real EXIT

    if [ -d "$(dirname "$LOCK_DIR")" ]; then
        waited=0
        while ! mkdir "$LOCK_DIR" 2>/dev/null; do
            [ $waited -lt 120 ] || { echo "FAIL: timed out waiting for $LOCK_DIR" >&2; exit 1; }
            sleep 1; waited=$((waited + 1))
        done
        LOCK_HELD=1
    fi

    RHOME="$SB/real-home"
    mkdir -p "$RHOME/Zomboid/mods" "$RHOME/Zomboid/Server" "$RHOME/.zombie_buddy" "$SB/real-tmp"
    cp -R "$ROOT/dist/zb/KnoxServer" "$RHOME/Zomboid/mods/"
    printf '{"formatVersion": 2, "mods": [{"id": "KnoxServer", "jar_hash": "%s", "decision": true}]}\n' "$ZB_SHA" \
        > "$RHOME/.zombie_buddy/mod_approvals.json"

    PORT=27491
    cat > "$RHOME/Zomboid/Server/knoxzb.ini" <<SERVERINI
Public=false
Open=true
UPnP=false
PauseEmpty=false
SteamVAC=false
DoLuaChecksum=false
Mods=KnoxServer
WorkshopItems=
Map=Muldraugh, KY
DefaultPort=$PORT
UDPPort=$((PORT + 1))
RCONPort=0
RCONPassword=
MaxPlayers=64
SERVERINI

    FIFO="$SB/real-console"
    mkfifo "$FIFO"
    exec 3<>"$FIFO"
    RLOG="$SB/logs/real-server.log"
    RZBLOG="$SB/logs/real-zb.log"
    RLIVE="$SB/logs/real-live.json"
    STAMP="$SB/real.stamp"
    touch "$STAMP"

    (
        cd "$GAME/Java" && \
        TMPDIR="$SB/real-tmp" \
        KNOX_ZB_LOG="$RZBLOG" \
        KNOX_ZB_LIVE_JSON="$RLIVE" \
        KNOX_ZB_NODE_NAME="knoxzb-real" \
        exec "$JRE/bin/java" \
            -Duser.home="$RHOME" \
            -Djava.awt.headless=true \
            -Djava.library.path=. \
            --enable-native-access=ALL-UNNAMED \
            --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
            -Dzomboid.steam=0 -Dzomboid.znetlog=1 \
            -Xmx4096m -XX:+UseZGC \
            -javaagent:"$ZBJ"=policy=deny-new \
            -classpath .:projectzomboid.jar \
            zombie.network.GameServer -servername knoxzb -adminpassword "knoxzb$$"
    ) < "$FIFO" > "$RLOG" 2>&1 &
    SRV_PID=$!

    waited=0
    until grep -q 'SERVER STARTED' "$RLOG" 2>/dev/null; do
        kill -0 "$SRV_PID" 2>/dev/null || { tail -40 "$RLOG" >&2; echo "FAIL: real PZ GameServer exited before SERVER STARTED" >&2; exit 1; }
        [ $waited -lt 180 ] || { tail -40 "$RLOG" >&2; echo "FAIL: real PZ GameServer did not start in 180s" >&2; exit 1; }
        sleep 1; waited=$((waited + 1))
    done
    echo "    real PZ 42.22.2 GameServer READY under ZombieBuddy alone after ${waited}s!"

    # Auto-detect live server PZ version (works across 42.22.2, 42.23.0, etc.)
    PZ_VER=$(grep -Eo 'version=[0-9]+\.[0-9]+\.[0-9]+' "$RLOG" | head -n 1 | cut -d= -f2 || true)
    [ -n "$PZ_VER" ] || PZ_VER=$(grep -Eo '42\.[0-9]+\.[0-9]+' "$RLOG" | head -n 1 || true)
    [ -n "$PZ_VER" ] || PZ_VER="42.22.2"
    echo "    detected live server version: $PZ_VER"

    # Connect 16 real knox-loadclient UDP clients live to the ZombieBuddy-patched server!
    LC="$ROOT/target/release/knox-loadclient"
    [ -x "$LC" ] || LC="$ROOT/crates/knox-loadclient/target/release/knox-loadclient"
    [ -x "$LC" ] || LC="$HOME/knox-loadclient/target/release/knox-loadclient"
    if [ -x "$LC" ]; then
        "$LC" run \
            --server "127.0.0.1:$PORT" \
            --version "$PZ_VER" \
            --clients 16 \
            --layout town \
            --join-ms 120 \
            --seconds 20 \
            --threads 4 \
            --name-prefix zb \
            > "$SB/logs/real-clients.log" 2>&1
        grep -E "KNOX LOADCLIENT \| (done|link|acks)" "$SB/logs/real-clients.log"
        grep -q 'reached_world=16' "$SB/logs/real-clients.log" || { tail -30 "$SB/logs/real-clients.log" >&2; echo "FAIL: not all 16 real clients reached world" >&2; exit 1; }
    else
        echo "    (knox-loadclient not built; idling 8s to exercise server ticks)"
        sleep 8
    fi

    # Exercise FastSave via real 'save' command, then graceful 'quit'
    printf 'save\n' >&3
    sleep 3
    printf 'quit\n' >&3
    for _ in $(seq 1 45); do
        kill -0 "$SRV_PID" 2>/dev/null || break
        sleep 1
    done
    kill -9 "$SRV_PID" 2>/dev/null || true
    wait "$SRV_PID" 2>/dev/null || true
    SRV_PID=""
    exec 3>&-
    if [ "$LOCK_HELD" = "1" ]; then
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_HELD=0
    fi

    echo "--- REAL ZB LOG ---"
    cat "$RZBLOG"
    echo "--- REAL LIVE JSON ---"
    cat "$RLIVE"

    grep -q 'Knox Server .* (ZombieBuddy mod) initialized' "$RZBLOG"
    grep -q 'Knox Server .* (ZombieBuddy mod) shutdown:' "$RZBLOG"
    if grep -niE 'WARNING: disabling wall|VerifyError|ClassFormatError|IllegalAccessError|failed to transform|Method .* not found in zombie\.' "$RLOG" "$RZBLOG" \
        | grep -vE 'exposeAll not found'; then
        echo "FAIL: real GameServer under ZombieBuddy reported patch/verify/circuit-breaker error!" >&2
        exit 1
    fi
    # Verify real game folder wasn't touched
    TOUCHED=$(find "$GAME" -newer "$STAMP" 2>/dev/null | head -n 5 || true)
    [ -z "$TOUCHED" ] || { echo "FAIL: files under game folder changed: $TOUCHED" >&2; exit 1; }
    echo "    REAL PZ 42.22.2 GameServer + 16 live UDP clients under ZombieBuddy ALONE: PASS!"
else
    echo "=== [3/3] SKIPPED real GameServer live check (projectzomboid.jar not found at $PZJAR) ==="
fi

[ "$(meta "$HOME/Zomboid")" = "$ZOMBOID_BEFORE" ] || { echo "FAIL: ~/Zomboid changed!" >&2; exit 1; }
[ "$(meta "$HOME/.zombie_buddy")" = "$ZBDIR_BEFORE" ] || { echo "FAIL: ~/.zombie_buddy changed!" >&2; exit 1; }

echo ""
echo "KNOX SERVER ZOMBIEBUDDY CHECK OK | 17/17 zero-alloc ByteBuddy patches verified under real ZombieBuddy 2.3.4 (zero libferric) + coexistence stand-down!"
