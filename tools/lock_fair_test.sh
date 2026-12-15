#!/bin/bash
# lock_fair.sh's rule, on a throw-away waiters folder.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
W="$1"; mkdir -p "$W"
export KNOX_LOCK_WAITERS="$W"
. "$ROOT/lock_fair.sh"
t() { local a; a=$(date +%s); "$@" > "$W/out.txt"; echo $(( $(date +%s) - a )); }
ok=0; bad=0
check() { if [ "$2" = 1 ]; then ok=$((ok + 1)); echo "  ok   $1"; else bad=$((bad + 1)); echo "  FAIL $1"; fi; }
# 1. nobody listed: no wait.
s=$(t knox_lock_yield 10); check "nobody listed: ${s}s" $([ "$s" -le 1 ] && echo 1 || echo 0)
# 2. this process's own file: no wait.
knox_waiter_on "self test"; check "own file written: $(cat "$W/$$.txt")" $(grep -c "pid $$" "$W/$$.txt")
check "own file names who, what and since" $(grep -cE "^knox-server: self test \(pid [0-9]+\) waiting since [0-9:]+Z$" "$W/$$.txt")
s=$(t knox_lock_yield 10); check "only this process listed: ${s}s" $([ "$s" -le 1 ] && echo 1 || echo 0)
knox_waiter_off; check "own file removed" $([ ! -e "$W/$$.txt" ] && echo 1 || echo 0)
# 3. a dead pid's file is stale: removed, no wait.
( exit 0 ) & dead=$!; wait $dead 2>/dev/null || true
echo "someone: gone" > "$W/$dead.txt"
s=$(t knox_lock_yield 10); check "a dead waiter: ${s}s, file removed" $([ "$s" -le 1 ] && [ ! -e "$W/$dead.txt" ] && echo 1 || echo 0)
# 4. a live waiter that leaves after 3 s: yield waits for it, then returns.
/bin/sleep 30 & live=$!
echo "someone: realgame.sh (pid $live) waiting" > "$W/$live.txt"
( /bin/sleep 3; rm -f "$W/$live.txt" ) &
s=$(t knox_lock_yield 20); check "a live waiter that leaves at 3 s: yielded ${s}s" $([ "$s" -ge 2 ] && [ "$s" -le 6 ] && echo 1 || echo 0)
check "it said so: $(head -1 "$W/out.txt" | cut -c1-80)" $(grep -c "letting a listed waiter go first" "$W/out.txt")
# 5. a live waiter that never leaves: yield gives up at its limit and leaves the file.
echo "someone: stuck (pid $live) waiting" > "$W/$live.txt"
s=$(t knox_lock_yield 4); check "a live waiter that stays: gave up after ${s}s (limit 4), its file kept" $([ "$s" -ge 4 ] && [ "$s" -le 6 ] && [ -e "$W/$live.txt" ] && echo 1 || echo 0)
kill $live 2>/dev/null; wait $live 2>/dev/null || true
# 6. a file that is not a pid is left alone and not waited for.
echo x > "$W/notes.txt"
s=$(t knox_lock_yield 5); check "a non-pid file: ${s}s, kept" $([ "$s" -le 1 ] && [ -e "$W/notes.txt" ] && echo 1 || echo 0)
echo "lock_fair test: $ok ok, $bad failed"
[ "$bad" = 0 ]
