#!/bin/bash
# The thread-priority raise (src/priority.rs), paired: four 60 s out-of-reach door runs, each with
# 10 busy loops on the machine, in the order off, on, off, on, so each side has two runs and the
# spread is known. The busy loops start only once that run holds the server lock (its tag shows in
# the lock's purpose), so nobody waiting is slowed; their pids are kept and killed by pid after
# each run and in the EXIT trap.
#
# Other lists of runs: prio-ab.sh TAG:DOOR-ARGS:BUSY ... (BUSY 1 = 10 busy loops, 0 = none), e.g.
#   prio-ab.sh down-quiet::0 down-busy-a::1 down-busy-b::1
#   prio-ab.sh "base-busy:--no-readiness:1:600"   (a 4th field: a warm-up in s, the loops on
#                                          under the lock before the run starts; KNOX_LAYERS_WARM_S)
#   prio-ab.sh "sh4-quiet:--shards 4:0"   (flags as the door takes them, with spaces; the door
#                                          refuses "--shards=4")
S="${PRIO_OUT:-$HOME/Knox Server/sandbox/layers}"   # where the runs' outputs and busy.pids go
cd ~/"Knox Server" || exit 1
WATCH=""
stop_busy() {
    [ -z "$WATCH" ] || kill "$WATCH" 2>/dev/null; WATCH=""
    for p in $(cat "$S/busy.pids" 2>/dev/null); do kill "$p" 2>/dev/null; done
    rm -f "$S/busy.pids"
}
trap stop_busy EXIT
run() {
    local tag=$1 args=$2 busy=${3:-1} warm=${4:-0}
    rm -f "$S/busy.pids" "$S/border-$tag.out"   # no earlier run's "start" line for the watcher
    if [ "$busy" = 1 ]; then
        # Not at the lock: layers.sh then waits for the load to drop below 10, which the loops
        # would hold up for its full 10 min. At its "start" line, after its gates.
        # With a warm-up (the 4th field, s), at the lock instead: layers then waits that long
        # with the loops on (KNOX_LAYERS_WARM_S), skipping its load gate.
        ( if [ "$warm" -gt 0 ] && [ "${KNOX_LAYERS_QUIET_S:-0}" -gt 0 ]; then
              # The quiet gate first (layers.sh prints "quiet:" once the machine has been quiet).
              until grep -q "\] [0-9:]*Z quiet: " "$S/border-$tag.out" 2>/dev/null; do sleep 1; done
          elif [ "$warm" -gt 0 ]; then
              until grep -q "$tag" ~/knox-acoustics-rebuild/verify/sandbox/.server-lock/purpose 2>/dev/null; do sleep 1; done
          else
              until grep -q "start (cross)" "$S/border-$tag.out" 2>/dev/null; do sleep 1; done
          fi
          for i in $(seq 1 10); do yes > /dev/null & echo $! >> "$S/busy.pids"; done
          echo "busy loops started $(date -u +%H:%M:%SZ) for $tag: $(tr '\n' ' ' < "$S/busy.pids")" ) &
        WATCH=$!
    fi
    KNOX_LAYERS_WARM_S="$warm" KNOX_LAYERS_OWN_PIDS_FILE="$S/busy.pids" KNOX_LAYERS_CROSS_BORDER=1 KNOX_LAYERS_CROSS_KEEPERS=1 KNOX_LAYERS_CROSS_SAVE_WAKE=1 KNOX_LAYERS_CROSS_FORGET_ZOMBIES=1 \
    KNOX_LAYERS_CROSS_WORLD_FROM="$HOME/Knox Server/sandbox/layers/world-border" \
    KNOX_LAYERS_MOD_DIR="$HOME/Knox Server/sandbox/layers/pinned-05d5333a" KNOX_LAYERS_BORDER_SLOTS=1 \
    KNOX_LAYERS_BORDER_KEEP_BOTH=0 KNOX_LAYERS_LOCK_WAIT_S=3000 KNOX_LAYERS_BORDER_X=7500 KNOX_LAYERS_BORDER_MODE=out \
    KNOX_LAYERS_BORDER_S=60 KNOX_LAYERS_DOOR_ARGS="$args" KNOX_LAYERS_TAG="$tag" ./layers.sh cross > "$S/border-$tag.out" 2>&1
    echo "== $tag exit $?"
    stop_busy
    echo "busy loops stopped $(date -u +%H:%M:%SZ)"
    grep -E "LAYERS FAILED|HELD|door delay|window of|machine in|kept in" "$S/border-$tag.out" | grep -v '^LAYERS CROSS BORDER | event' | cut -c1-700
    local K; K=$(sed -n 's/.*logs kept in //p' "$S/border-$tag.out")
    echo "slow passes: $(grep -c 'slow pass' "$K/frontdoor.log")"
    grep "thread priority" "$K/frontdoor.log" | sort | uniq -c
}
if [ $# -gt 0 ]; then
    for spec in "$@"; do
        IFS=: read -r tag args busy warm <<< "$spec"
        run "$tag" "$args" "${busy:-1}" "${warm:-0}"
    done
    exit 0
fi
run prio-off-a "--no-raise-priority"
run prio-on-a ""
run prio-off-b "--no-raise-priority"
run prio-on-b ""
