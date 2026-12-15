#!/bin/bash
# tools/mods_loaded_check.sh RUN_DIR [EXPECTED]: did this probe run's server load every mod it was
# given? PASS when the ferric agent approved at least EXPECTED hashes (default: the files in
# RUN_DIR/mods, which mmo_probe.sh fills per run since 2026-11-30; 4 for older runs) and refused no
# jar ("rc -6"). Request 6's W2-stock half (approved 1, every knox-ferric jar rc -6) must FAIL.
RUN=${1:?run dir}; LOG="$RUN/ferric.log"
[ -f "$LOG" ] || { echo "mods check: FAIL: no $LOG"; exit 1; }
if [ -n "${2:-}" ]; then want=$2; elif [ -d "$RUN/mods" ]; then want=$(find "$RUN/mods" -maxdepth 1 -type f | wc -l | tr -d ' '); else want=4; fi
got=$(grep -o "[0-9]* approved hash" "$LOG" | head -1 | cut -d' ' -f1); got=${got:-0}
refused=$(grep -c "rc -6" "$LOG")
if [ "$got" -ge "$want" ] && [ "$refused" -eq 0 ]; then
    echo "mods check: PASS: approved $got of $want, no jar refused ($RUN)"
else
    echo "mods check: FAIL: approved $got of $want, $refused lines with a refused jar (rc -6) ($RUN)"; exit 1
fi
