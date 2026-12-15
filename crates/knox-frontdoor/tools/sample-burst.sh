#!/bin/bash
# Profiles the door during the server's ObjectModData burst (t = 47 s after the door starts in
# the out-of-reach runs): waits for a new door to start (its "listening ... pid N" line in the
# cross run's frontdoor.log, after this script started), then runs macOS `sample` on that pid
# for SECONDS seconds from AT_S seconds after its start. Only the door's own pid is sampled.
LOG="${1:?usage: sample-burst.sh FRONTDOOR_LOG OUT_FILE [AT_S] [SECONDS]}"; OUT="${2:?}"; AT_S="${3:-45}"; SECS="${4:-5}"
start=$(date +%s)
pid=""
until [ -n "$pid" ]; do
    if [ -f "$LOG" ] && [ "$(stat -f %m "$LOG")" -ge "$start" ]; then
        pid=$(sed -n 's/.*listening on .* | pid \([0-9]*\)$/\1/p' "$LOG" | head -1)
    fi
    [ -n "$pid" ] || sleep 0.5
done
t0=$(date +%s)
echo "door pid $pid started near $(date -u -r "$t0" +%H:%M:%SZ); sampling from +$AT_S s for $SECS s"
sleep "$AT_S"
kill -0 "$pid" 2>/dev/null || { echo "door $pid gone before the sample"; exit 1; }
sample "$pid" "$SECS" -file "$OUT" > /dev/null 2>&1
echo "sample written to $OUT ($(wc -l < "$OUT") lines)"
