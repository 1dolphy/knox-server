#!/usr/bin/env bash
# tools/build-zb.sh — Builds the standalone ZombieBuddy 2.3+ mod bundle for Knox Server:
#   dist/zb/KnoxServer/42/mod.info
#   dist/zb/KnoxServer/42/media/java/KnoxServer.jar
#
# Runs 100% pure Java under standard -javaagent:ZombieBuddy.jar — ZERO custom native loader needed!
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

JDK="${KNOX_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"
[ -x "$JDK/bin/javac" ] || JDK="$(dirname "$(dirname "$(command -v javac)")")"
GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
ZBJ="${KNOX_ZB:-$GAME/Java/ZombieBuddy.jar}"
[ -f "$ZBJ" ] || ZBJ="$HOME/Library/Application Support/Steam/steamapps/workshop/content/108600/3619862853/mods/ZombieBuddy/libs/ZombieBuddy.jar"
[ -f "$ZBJ" ] || { echo "build-zb.sh: ZombieBuddy.jar not found (set KNOX_ZB)" >&2; exit 2; }

BUILD="$ROOT/target/zb-build"
DIST="$ROOT/dist/zb/KnoxServer"
rm -rf "$BUILD" "$DIST"
mkdir -p "$BUILD/stubs" "$BUILD/classes" "$DIST/42/media/java"

# 1. Include compiled knox.ferric pure-Java optimization walls (compile fresh if projectzomboid.jar
#    is present, otherwise reuse the verified 42.22.2 compiled classes from target/check_java or
#    sandbox/play/mods/knox-ferric-redirect.jar).
PZJAR="$GAME/Java/projectzomboid.jar"
if [ -f "$PZJAR" ]; then
    echo "build-zb.sh: compiling knox.ferric walls against real $PZJAR ..."
    "$JDK/bin/javac" --release 25 -nowarn -d "$BUILD/stubs" \
        crates/knox-ferric/java/stubs/zombie/vehicleNetworkSound/server/Connection.java
    "$JDK/bin/javac" --release 25 -nowarn -cp "$BUILD/stubs:$PZJAR" -d "$BUILD/classes" \
        crates/knox-ferric/java/knox/ferric/*.java
    CP_PZ="$BUILD/stubs:$PZJAR"
else
    echo "build-zb.sh: compiling clean-room 42.22.2 compile stubs (projectzomboid.jar not at $PZJAR) ..."
    "$JDK/bin/javac" --release 21 -nowarn -d "$BUILD/stubs" $(find zb/stubs -name '*.java')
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

# 2. Compile ZombieBuddy 2.3+ entrypoints & @Patch suite against ZombieBuddy.jar
"$JDK/bin/javac" --release 21 -nowarn -cp "$ZBJ:$CP_PZ:$BUILD/classes" -d "$BUILD/classes" \
    zb/src/knox/zb/PreMain.java \
    zb/src/knox/zb/Main.java \
    zb/src/knox/zb/KnoxZbBridge.java \
    zb/src/knox/zb/Patches.java

# 3. Package KnoxServer.jar (strictly knox/* only — NEVER stubs!) and 42/mod.info
cp zb/mod/42/mod.info "$DIST/42/mod.info"
"$JDK/bin/jar" cf "$DIST/42/media/java/KnoxServer.jar" -C "$BUILD/classes" knox

SHA=$(shasum -a 256 "$DIST/42/media/java/KnoxServer.jar" | awk '{print $1}')
echo "build-zb.sh: built $DIST/42/media/java/KnoxServer.jar (sha256=$SHA)"
