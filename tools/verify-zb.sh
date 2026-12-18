#!/usr/bin/env bash
# tools/verify-zb.sh — Verifies KnoxServer running under REAL ZombieBuddy 2.3+ ALONE
# (policy=deny-new, SHA-256 mod_approvals.json, ZERO custom libferric loader) AND coexistence
# when ferric is also present on the same JVM.
#
# Never touches ~/Zomboid, ~/.zombie_buddy, or Steam's Project Zomboid folder.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

JDK="${KNOX_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"
[ -x "$JDK/bin/java" ] || JDK="$(dirname "$(dirname "$(command -v java)")")"
GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
ZBJ="${KNOX_ZB:-$GAME/Java/ZombieBuddy.jar}"
[ -f "$ZBJ" ] || ZBJ="$HOME/Library/Application Support/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar"
[ -f "$ZBJ" ] || { echo "verify-zb.sh: ZombieBuddy.jar not found (set KNOX_ZB)" >&2; exit 2; }

"$ROOT/tools/build-zb.sh"

SB="$ROOT/target/zb-verify"
HOMEDIR="$SB/home"
rm -rf "$SB"
mkdir -p "$HOMEDIR/Zomboid/mods" "$HOMEDIR/.zombie_buddy" "$SB/harness" "$SB/logs"

cp -R "$ROOT/dist/zb/KnoxServer" "$HOMEDIR/Zomboid/mods/"
ZB_JAR="$HOMEDIR/Zomboid/mods/KnoxServer/42/media/java/KnoxServer.jar"
ZB_SHA=$(shasum -a 256 "$ZB_JAR" | awk '{print $1}')
printf '{"formatVersion": 2, "mods": [{"id": "KnoxServer", "jar_hash": "%s", "decision": true}]}\n' "$ZB_SHA" \
    > "$HOMEDIR/.zombie_buddy/mod_approvals.json"

# Compile clean-room 42.22.2 target stubs + ZbVerifyHarness
"$JDK/bin/javac" --release 21 -nowarn -cp "$ZBJ" -d "$SB/harness" \
    $(find zb/stubs -name '*.java') zb/verify/ZbVerifyHarness.java

echo "=== [1/2] Standalone ZombieBuddy 2.3.4 (policy=deny-new, ZERO libferric) ==="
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
if grep -niE 'VerifyError|ClassFormatError|failed to transform' "$SB/logs/standalone.out"; then
    echo "FAIL: bytecode transform error in standalone ZombieBuddy run" >&2
    exit 1
fi

echo "=== [2/2] Coexistence (ferric active + ZombieBuddy 2.3.4: bridge stands down) ==="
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

echo ""
echo "KNOX SERVER ZOMBIEBUDDY CHECK OK | 11/11 ByteBuddy patches woven under real ZombieBuddy 2.3.4 (zero libferric) + coexistence stand-down verified!"
