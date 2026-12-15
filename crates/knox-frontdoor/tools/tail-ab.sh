#!/bin/bash
# Two 60 s door runs, the same but for the machine's load: as found, then with 10 busy loops
# started here (pids kept and killed by pid). Reads the door delay, the machine line and the slow passes.
S="${TAIL_OUT:-$HOME/Knox Server/sandbox/layers}"   # where the runs' outputs and busy.pids go
cd ~/"Knox Server" || exit 1
BUSY=()
trap 'for p in "${BUSY[@]}" $(cat "$S/busy.pids" 2>/dev/null); do kill "$p" 2>/dev/null; done' EXIT
run() {
    local tag=$1
    KNOX_LAYERS_CROSS_BORDER=1 KNOX_LAYERS_CROSS_KEEPERS=1 KNOX_LAYERS_CROSS_SAVE_WAKE=1 KNOX_LAYERS_CROSS_FORGET_ZOMBIES=1 \
    KNOX_LAYERS_CROSS_WORLD_FROM="$HOME/Knox Server/sandbox/layers/world-border" \
    KNOX_LAYERS_MOD_DIR="$HOME/Knox Server/sandbox/layers/pinned-05d5333a" KNOX_LAYERS_BORDER_SLOTS=1 \
    KNOX_LAYERS_BORDER_KEEP_BOTH=0 KNOX_LAYERS_LOCK_WAIT_S=3000 KNOX_LAYERS_BORDER_X=7500 KNOX_LAYERS_BORDER_MODE=out \
    KNOX_LAYERS_BORDER_S=60 KNOX_LAYERS_TAG="$tag" ./layers.sh cross > "$S/border-$tag.out" 2>&1
    echo "== $tag exit $?"
    grep -E "LAYERS FAILED|HELD|door delay|window of|machine in|kept in" "$S/border-$tag.out" | grep -v '^LAYERS CROSS BORDER | event' | cut -c1-700
    local K; K=$(sed -n 's/.*logs kept in //p' "$S/border-$tag.out")
    echo "slow passes: $(grep -c 'slow pass' "$K/frontdoor.log")"
}
# KNOX_TAIL_ONLY_BUSY=1: only the loaded run (the as-found one done already, on the same build).
[ "${KNOX_TAIL_ONLY_BUSY:-0}" = 1 ] || run tail-asis
# The busy loops start only once this run holds the server lock, so nobody waiting is slowed.
# Their pids go to busy.pids and are killed by pid at the end (and in the EXIT trap).
rm -f "$S/busy.pids"
( until grep -q 'tail-busy10' ~/knox-acoustics-rebuild/verify/sandbox/.server-lock/purpose 2>/dev/null; do sleep 1; done
  for i in $(seq 1 10); do yes > /dev/null & echo $! >> "$S/busy.pids"; done
  echo "busy loops started $(date -u +%H:%M:%SZ): $(tr '\n' ' ' < "$S/busy.pids")" ) &
BUSY+=($!)
run tail-busy10
kill "${BUSY[0]}" 2>/dev/null
for p in $(cat "$S/busy.pids" 2>/dev/null); do kill "$p" 2>/dev/null; done
echo "busy loops stopped"
