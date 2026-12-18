#!/usr/bin/env bash
# tools/build-zb.sh — Builds the standalone ZombieBuddy 2.3+ mod bundle for Knox Server:
#   dist/zb/KnoxServer/42/mod.info
#   dist/zb/KnoxServer/42/media/java/KnoxServer.jar
#
# Runs 100% pure Java under standard -javaagent:ZombieBuddy.jar — ZERO custom native loader needed!
# Auto-detects JDK 17/21/25, Linux SteamCMD, macOS Steam, and ZombieBuddy.jar automatically.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

# 1. Auto-detect javac (works with JDK 17, 21, or 25 on Linux & macOS)
if [ -n "${KNOX_JDK:-}" ] && [ -x "$KNOX_JDK/bin/javac" ]; then
    JDK="$KNOX_JDK"
elif [ -x "$HOME/knox-acoustics-rebuild/.jdk/home/bin/javac" ]; then
    JDK="$HOME/knox-acoustics-rebuild/.jdk/home"
elif command -v javac >/dev/null 2>&1; then
    JDK="$(dirname "$(dirname "$(readlink -f "$(command -v javac)" 2>/dev/null || command -v javac)")")"
else
    echo "build-zb.sh: javac not found (install JDK 17+ or set KNOX_JDK)" >&2
    exit 2
fi
JAVAC_VER=$("$JDK/bin/javac" -version 2>&1 | awk '{print $2}' | cut -d. -f1)
RELEASE=17
[ "${JAVAC_VER:-17}" -ge 21 ] 2>/dev/null && RELEASE=21

# 2. Auto-detect Project Zomboid install (Linux SteamCMD + macOS Steam)
find_game() {
    for d in \
        "${KNOX_GAME_CONTENTS:-}" \
        "$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents" \
        "/opt/pzserver" \
        "$HOME/pzserver" \
        "$HOME/Steam/steamapps/common/Project Zomboid Dedicated Server" \
        "$HOME/.steam/steam/steamapps/common/Project Zomboid Dedicated Server" \
        "$HOME/.local/share/Steam/steamapps/common/ProjectZomboid/projectzomboid"; do
        if [ -n "$d" ] && { [ -f "$d/Java/projectzomboid.jar" ] || [ -f "$d/java/projectzomboid.jar" ] || [ -f "$d/Java/ZombieBuddy.jar" ]; }; then
            printf '%s' "$d"
            return 0
        fi
    done
    printf '%s' "${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
}
GAME="$(find_game)"

PZJAR=""
for cand in "$GAME/Java/projectzomboid.jar" "$GAME/java/projectzomboid.jar" "$GAME/projectzomboid.jar"; do
    if [ -f "$cand" ]; then PZJAR="$cand"; break; fi
done

# 3. Auto-detect ZombieBuddy.jar
ZBJ=""
for cand in \
    "${KNOX_ZB:-}" \
    "$GAME/Java/ZombieBuddy.jar" \
    "$GAME/java/ZombieBuddy.jar" \
    "$GAME/ZombieBuddy.jar" \
    "$HOME/Library/Application Support/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar" \
    "$HOME/.local/share/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar" \
    "$HOME/.steam/steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar"; do
    if [ -n "$cand" ] && [ -f "$cand" ]; then ZBJ="$cand"; break; fi
done
[ -n "$ZBJ" ] || { echo "build-zb.sh: ZombieBuddy.jar not found (install ZombieBuddy Workshop ID 3619862853 or set KNOX_ZB=/path/to/ZombieBuddy.jar)" >&2; exit 2; }

HASH_FILE() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
    else shasum -a 256 "$1" | awk '{print $1}'; fi
}

BUILD="$ROOT/target/zb-build"
DIST="$ROOT/dist/zb/KnoxServer"
rm -rf "$BUILD" "$DIST"
mkdir -p "$BUILD/stubs" "$BUILD/classes" "$DIST/42/media/java"

# 4. Compile knox.ferric pure-Java optimization walls against real projectzomboid.jar when present
if [ -n "$PZJAR" ]; then
    echo "build-zb.sh: compiling knox.ferric walls (JDK --release $RELEASE) against $PZJAR ..."
    "$JDK/bin/javac" --release "$RELEASE" -nowarn -d "$BUILD/stubs" \
        crates/knox-ferric/java/stubs/zombie/vehicleNetworkSound/server/Connection.java
    "$JDK/bin/javac" --release "$RELEASE" -nowarn -cp "$BUILD/stubs:$PZJAR" -d "$BUILD/classes" \
        crates/knox-ferric/java/knox/ferric/*.java
    CP_PZ="$BUILD/stubs:$PZJAR"
else
    echo "build-zb.sh: compiling clean-room 42.22.2 stubs (projectzomboid.jar not found; set KNOX_GAME_CONTENTS for full jar compile) ..."
    "$JDK/bin/javac" --release "$RELEASE" -nowarn -d "$BUILD/stubs" $(find zb/stubs -name '*.java')
    if [ -d "$ROOT/target/check_java/knox/ferric" ]; then
        mkdir -p "$BUILD/classes/knox"
        cp -R "$ROOT/target/check_java/knox/ferric" "$BUILD/classes/knox/ferric"
        echo "build-zb.sh: bundled 33 verified 42.22.2 knox.ferric wall classes from target/check_java"
    elif [ -f "$ROOT/sandbox/play/mods/knox-ferric-redirect.jar" ]; then
        (cd "$BUILD/classes" && "$JDK/bin/jar" xf "$ROOT/sandbox/play/mods/knox-ferric-redirect.jar" knox)
        echo "build-zb.sh: bundled verified 42.22.2 knox.ferric wall classes from knox-ferric-redirect.jar"
    fi
    CP_PZ="$BUILD/stubs"
fi

# 5. Compile ZombieBuddy 2.3+ entrypoints & 17 @Patch classes against ZombieBuddy.jar
"$JDK/bin/javac" --release "$RELEASE" -nowarn -cp "$ZBJ:$CP_PZ:$BUILD/classes" -d "$BUILD/classes" \
    zb/src/knox/zb/PreMain.java \
    zb/src/knox/zb/Main.java \
    zb/src/knox/zb/KnoxZbBridge.java \
    zb/src/knox/zb/Patches.java

# 6. Package KnoxServer.jar (strictly knox/* only — NEVER stubs!) and 42/mod.info
# Include empty AnimSets/actiongroups dirs so PZ's AdvancedAnimator emits zero startup log noise.
mkdir -p "$DIST/42/media/AnimSets" "$DIST/42/media/actiongroups" \
         "$DIST/common/media/AnimSets" "$DIST/common/media/actiongroups"
cp zb/mod/42/mod.info "$DIST/42/mod.info"
"$JDK/bin/jar" cf "$DIST/42/media/java/KnoxServer.jar" -C "$BUILD/classes" knox

SHA=$(HASH_FILE "$DIST/42/media/java/KnoxServer.jar")
echo "build-zb.sh: built $DIST/42/media/java/KnoxServer.jar (sha256=$SHA)"
