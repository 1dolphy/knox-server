# lock_fair.sh: the shared server lock's fairness rule (conductor's decision 37, 2026-11-29 22:00Z).
# Sourced by mmo_probe.sh, play-server.sh, engine_ferric.sh and layers.sh. bash; safe under `set -eu`.
#
# The lock is a mkdir, so whoever asks first after a release wins, and a series that gives it back
# and takes it again at once starves everyone else. The rule, for every session:
#   1. A waiter lists itself in <notes>/lock-waiters/<pid>.txt (who, what, since when) while it
#      waits, and removes the file when it has the lock or gives up.
#   2. After a release and before taking the lock again in the same series: if a live process that
#      is not this one is listed, wait until it is gone, at most 120 s. A file whose pid is dead
#      is stale and is removed.
#   3. Poll every second.
# The same rule as knox_lock_take / knox_lock_yield in ~/knox-acoustics-rebuild/verify/serverlock.sh.
KNOX_LOCK_WAITERS="${KNOX_LOCK_WAITERS:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/lock-waiters}"

# knox_waiter_on WHAT: list this process as waiting for the lock.
knox_waiter_on() {
    [ -d "$(dirname "$KNOX_LOCK_WAITERS")" ] || return 0
    mkdir -p "$KNOX_LOCK_WAITERS" 2>/dev/null || return 0
    printf '%s: %s (pid %s) waiting since %s\n' "${KNOX_LOCK_WHO:-knox-server}" "$1" "$$" "$(date -u +%H:%M:%SZ)" > "$KNOX_LOCK_WAITERS/$$.txt" 2>/dev/null || true
    return 0
}

# knox_waiter_off: this process no longer waits (it has the lock, gave up, or is exiting).
knox_waiter_off() {
    rm -f "$KNOX_LOCK_WAITERS/$$.txt" 2>/dev/null || true
    return 0
}

# knox_lock_yield [SECONDS]: let listed waiters go first. Returns once no live process other than
# this one is listed, or after SECONDS (default 120). Prints how long it waited, if at all.
knox_lock_yield() {
    local limit="${1:-120}" waited=0 any f p
    while [ "$waited" -lt "$limit" ]; do
        any=""
        for f in "$KNOX_LOCK_WAITERS"/*.txt; do
            [ -f "$f" ] || continue
            p=$(basename "$f" .txt)
            [ "$p" != "$$" ] || continue
            case "$p" in ''|*[!0-9]*) continue ;; esac
            if kill -0 "$p" 2>/dev/null; then any="$p"; else rm -f "$f" 2>/dev/null || true; fi
        done
        [ -n "$any" ] || break
        [ "$waited" -gt 0 ] || echo "[lock] letting a listed waiter go first (pid $any: $(head -1 "$KNOX_LOCK_WAITERS/$any.txt" 2>/dev/null | cut -c1-100))"
        sleep 1; waited=$((waited + 1))
    done
    [ "$waited" = 0 ] || echo "[lock] yielded ${waited}s"
    return 0
}
