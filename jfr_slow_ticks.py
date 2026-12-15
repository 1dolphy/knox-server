#!/usr/bin/env python3
"""What the server's main thread did during its slowest ticks, from a Java Flight Recorder file.

    python3 -I jfr_slow_ticks.py <run dir> [path/to/jdk]

<run dir> is an mmo_probe.sh run made with KNOX_PROBE_JFR=1: it holds knox_ferric.results (the
slowest ticks with their wall-clock ends, `slow_tick_N=...`) and server.jfr. The JDK's `jfr` tool
(default: ~/knox-acoustics-rebuild/.jdk/home, read only) prints the recording as JSON.

For each slow tick it lists, for the main loop's thread (the thread whose samples run
GameServer.main), every blocking event that overlaps the tick (monitor enter, park, sleep,
monitor wait), longest first, with the top frames, and the execution samples taken inside the
tick by leaf method and by the first `zombie.` frame. As a baseline it gives the same sample
counts for the run's median tick length, so "more samples in X than usual" can be read off.

Then, over all the measured ticks, where the main loop thread's samples go below a few roots
(`ROOTS`: packet handling, the world update, the zombie packer): the methods one and two calls
below each root, by share of that root's samples. The method hooks time whole methods; this shows
what inside them costs.
"""
import os
import re
import subprocess
import sys
from collections import Counter
from datetime import datetime

BLOCKING = ["jdk.JavaMonitorEnter", "jdk.ThreadPark", "jdk.ThreadSleep", "jdk.JavaMonitorWait"]
SAMPLES = ["jdk.ExecutionSample", "jdk.NativeMethodSample"]
ROOTS = [
    "GameServer.mainLoopDealWithNetData",
    "IsoWorld.update",
    "IsoWorld.updateWorld",
    "IsoCell.update",
    "IsoCell.ProcessObjects",
    "MovingObjectUpdateSchedulerUpdateBucket.postupdate",
    "IsoPlayer.update",
    "IsoAnimal.update",
    "GameEntityManager.Update",
    "MovingObjectUpdateSchedulerUpdateBucket.update",
    "ServerMap.postupdate",
    "NetworkZombiePacker.postupdate",
    "IsoPlayer.updateLOS",
]


def ts(s):
    # "2026-11-28T20:01:02.123456789Z" -> unix ms (float)
    m = re.match(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(\.\d+)?(Z|[+-]\d\d:?\d\d)", s)
    base = datetime.strptime(m.group(1) + ("+0000" if m.group(3) == "Z" else m.group(3).replace(":", "")), "%Y-%m-%dT%H:%M:%S%z")
    return base.timestamp() * 1000.0 + (float(m.group(2)) * 1000.0 if m.group(2) else 0.0)


def dur_ms(s):
    # ISO-8601 duration as jfr prints it: "PT0.012345S", "PT1M2.5S", or "0 s"
    if not s or not s.startswith("PT"):
        return 0.0
    m = re.match(r"PT(?:(\d+)H)?(?:(\d+)M)?(?:([\d.]+)S)?", s)
    h, mi, se = (float(m.group(i) or 0) for i in (1, 2, 3))
    return (h * 3600 + mi * 60 + se) * 1000.0


def stream_events(cmd):
    """Events from `jfr print --json`, read line by line: these outputs run to gigabytes, and one
    json.loads of them needs many times that in memory. Relies on the layout jfr writes: per event
    "type" at 6 spaces; "startTime", "duration", the thread ("sampledThread" / "eventThread") and
    "stackTrace" at 8; the thread's "javaName" at 10; per frame the class "name" at 16 and the
    method "name" at 14. Each event comes back in json's shape, with its frames already joined
    (`_frames`, interned)."""
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, errors="replace")
    ev, key, cls = None, None, None

    def val(line):
        return line.split(":", 1)[1].strip().rstrip(",").strip().strip('"')

    for line in p.stdout:
        n = len(line) - len(line.lstrip(" "))
        t = line.lstrip(" ")
        if n == 6 and t.startswith('"type": "'):
            if ev is not None:
                yield ev
            ev = {"type": val(line), "values": {}, "_frames": []}
            key, cls = None, None
        elif ev is None:
            continue
        elif n == 8 and t.startswith('"'):
            key = t.split('"', 2)[1]
            if key in ("startTime", "duration"):
                ev["values"][key] = val(line)
        elif n == 10 and key in ("sampledThread", "eventThread") and t.startswith('"javaName":'):
            ev["values"][key] = {"javaName": val(line)}
        elif key == "stackTrace" and n == 16 and t.startswith('"name":'):
            cls = val(line).replace("\\/", "/").replace("/", ".")
        elif key == "stackTrace" and n == 14 and t.startswith('"name":') and cls is not None:
            ev["_frames"].append(sys.intern(cls + "." + val(line)))
            cls = None
    if ev is not None:
        yield ev
    if p.wait() != 0:
        raise SystemExit(f"jfr print failed ({p.returncode})")


def frames(ev):
    if "_frames" in ev:
        return ev["_frames"]
    st = ev["values"].get("stackTrace") or {}
    out = []
    for f in st.get("frames", []) or []:
        meth = f.get("method") or {}
        cls = (meth.get("type") or {}).get("name", "?")
        out.append(f"{cls.replace('/', '.')}.{meth.get('name', '?')}")
    return out


def thread_name(ev):
    t = ev["values"].get("eventThread") or ev["values"].get("sampledThread") or {}
    return t.get("javaName") or t.get("osName") or "?"


def main():
    run = sys.argv[1]
    jdk = sys.argv[2] if len(sys.argv) > 2 else os.path.expanduser("~/knox-acoustics-rebuild/.jdk/home")
    kv = {}
    for line in open(os.path.join(run, "knox_ferric.results"), errors="replace"):
        if "=" in line:
            k, v = line.rstrip("\n").split("=", 1)
            kv[k] = v
    n = int(kv.get("slow_ticks_count", "0"))
    slow = []
    for i in range(1, n + 1):
        m = re.match(r"tick (\d+) update_us ([\d.]+) end_unix_ms (\d+)", kv.get(f"slow_tick_{i}", ""))
        if m:
            slow.append((int(m.group(1)), float(m.group(2)) / 1000.0, float(m.group(3))))
    median_ms = float(kv.get("slow_update_median_us", "0")) / 1000.0
    events = list(stream_events(
        [os.path.join(jdk, "bin", "jfr"), "print", "--json", "--stack-depth", "256", "--events", ",".join(BLOCKING + SAMPLES), os.path.join(run, "server.jfr")]
    ))
    # The main loop's thread: most samples with GameServer.main on the stack.
    owner = Counter(thread_name(e) for e in events if e["type"] in SAMPLES and any(f.endswith("GameServer.main") for f in frames(e)))
    if not owner:
        print("JFR: no sample shows GameServer.main; nothing to attribute")
        return
    main_thread = owner.most_common(1)[0][0]
    mine = [e for e in events if thread_name(e) == main_thread]
    samples = [(ts(e["values"]["startTime"]), e) for e in mine if e["type"] in SAMPLES]
    blocking = [(ts(e["values"]["startTime"]), dur_ms(e["values"].get("duration", "")), e) for e in mine if e["type"] in BLOCKING]
    w = kv.get("slow_window_unix_ms", "0,0").split(",")
    w0, w1 = float(w[0]), float(w[1])
    in_window = [t for t, _ in samples if w0 <= t <= w1]
    # The loop's sleep between ticks is all but unsampled (a sleeping thread is in native code),
    # so the samples are working time: report them per tick, not per wall-clock millisecond.
    ticks = max(int(kv.get("server_ticks_measured", "0") or 0), 1)
    print(f"JFR | main loop thread '{main_thread}': {len(in_window)} samples over the measured ticks "
          f"({len(in_window) / ticks:.1f} a tick on average; median tick {median_ms:.1f} ms; shares below are of working time); "
          f"blocking events recorded: {len(blocking)}")
    for tick, upd, end in slow:
        start = end - upd
        bl = sorted(((d, e) for t, d, e in blocking if t < end + 2 and t + d > start - 2), key=lambda x: -x[0])
        sm = [e for t, e in samples if start - 2 <= t <= end + 2]
        leaf = Counter((frames(e) or ["?"])[0] for e in sm)
        game = Counter(next((f for f in frames(e) if f.startswith("zombie.")), "?") for e in sm)
        print(f"JFR |   tick {tick}: {upd:.1f} ms | blocked: " + (", ".join(
            f"{e['type'].split('.')[-1]} {d:.1f} ms at {' < '.join(frames(e)[:3])}" for d, e in bl[:4]) or "nothing recorded"))
        print(f"JFR |     {len(sm)} samples inside; leaf: " + ", ".join(f"{k} x{v}" for k, v in leaf.most_common(4))
              + " | first game frame: " + ", ".join(f"{k} x{v}" for k, v in game.most_common(4)))
    measured = [e for t, e in samples if w0 <= t <= w1]
    for root in ROOTS:
        child, grand = Counter(), Counter()
        n = 0
        for e in measured:
            fr = frames(e)
            k = next((i for i in range(len(fr) - 1, -1, -1) if fr[i].endswith(root)), None)
            if k is None:
                continue
            n += 1
            child[fr[k - 1] if k >= 1 else "(self)"] += 1
            grand[" > ".join(fr[max(k - 2, 0):k][::-1]) if k >= 1 else "(self)"] += 1
        if n == 0:
            print(f"JFR | below {root}: no samples")
            continue
        top = lambda c: ", ".join(f"{name} {100.0 * v / n:.0f}%" for name, v in c.most_common(8))
        print(f"JFR | below {root} ({n} samples, {100.0 * n / max(len(measured), 1):.0f}% of the thread's): {top(child)}")
        print(f"JFR |   two calls down: {top(grand)}")


if __name__ == "__main__":
    main()
