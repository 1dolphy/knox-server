#!/bin/bash
# The front door's suite (knox-frontdoor): clippy with every lint a failure (the owner, 19:52Z:
# "clippy runs in every suite and a lint is a failure"), the crate's tests in both builds (plain
# relay, --features terminate, and --features socket-time, the measurement build of 6.C's socket
# wait), and a byte-compile of the Python tools the border runs use.
# Prints "FRONTDOOR CHECK OK" last, or stops at the first failure with its output.
#
# It is a build, so it does not run while anyone holds the server lock (the conductor,
# 2026-11-30 12:10Z: "hold your builds while anyone holds the lock").
set -euo pipefail
cd "$(dirname "$0")/../.."
# The lock's purpose is written in the lock folder (layers.sh) or in the conductor's notes folder
# (mmo_probe.sh), so both are read.
LOCK_DIR="$HOME/knox-acoustics-rebuild/verify/sandbox/.server-lock"
if [ -d "$LOCK_DIR" ]; then
    WHY=$(cat "$LOCK_DIR/purpose" "$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/server-lock-purpose.txt" 2>/dev/null | head -2 | tr '\n' ' ' || true)
    # The holder may be this check's own caller (a run that builds under its own lock).
    if [ "${KNOX_CHECK_UNDER_MY_LOCK:-0}" != 1 ]; then
        echo "FRONTDOOR CHECK: the server lock is held (${WHY:-no purpose written}); not building now" >&2
        exit 3
    fi
fi
echo "[check] $(cargo clippy --version)"
for features in "" "--features terminate" "--features socket-time"; do
    # shellcheck disable=SC2086  # $features is one optional flag pair
    cargo clippy --offline -p knox-frontdoor $features --all-targets -- -D warnings
    # shellcheck disable=SC2086
    cargo test --offline --release -p knox-frontdoor $features
done
for t in crates/knox-frontdoor/tools/*.py; do
    python3 -I -c 'import ast, sys; ast.parse(open(sys.argv[1]).read(), sys.argv[1])' "$t"
done
echo "FRONTDOOR CHECK OK"
