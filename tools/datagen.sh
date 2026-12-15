#!/bin/bash
# tools/datagen.sh — Regenerate canonical PZ 42.22.2 data tables from projectzomboid.jar
# and verify byte-for-byte determinism across two independent runs (Gates G2.1 & G2.2).
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

JDK="${KNOX_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"
GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JAR="$GAME/Java/projectzomboid.jar"
OUT="${1:-$ROOT/generated/42.22.2}"

[ -x "$JDK/bin/javac" ] || { echo "datagen: missing JDK 25 at $JDK" >&2; exit 1; }
[ -f "$JAR" ] || { echo "datagen: missing projectzomboid.jar at $JAR" >&2; exit 1; }

TMP="$ROOT/target/datagen_tmp"
rm -rf "$TMP" && mkdir -p "$TMP/classes" "$TMP/run1" "$TMP/run2"
"$JDK/bin/javac" --release 25 -Xlint:all -Werror -cp "$JAR" -d "$TMP/classes" "$ROOT/oracle/datagen/PzDatagen.java"
"$JDK/bin/java" --enable-native-access=ALL-UNNAMED -cp "$TMP/classes:$JAR" PzDatagen "$TMP/run1"
"$JDK/bin/java" --enable-native-access=ALL-UNNAMED -cp "$TMP/classes:$JAR" PzDatagen "$TMP/run2"

# Gate G2.2: byte-identical on rerun.
H1=$(cd "$TMP/run1" && shasum -a 256 *.json)
H2=$(cd "$TMP/run2" && shasum -a 256 *.json)
[ "$H1" = "$H2" ] || { echo "datagen FAILED: non-deterministic output!" >&2; exit 1; }

mkdir -p "$OUT"
cp "$TMP/run1"/*.json "$OUT/"
(cd "$OUT" && shasum -a 256 *.json > SHA256SUMS)
rm -rf "$TMP"
echo "datagen G2.1+G2.2 PASS (byte-identical rerun verified -> $OUT)"
