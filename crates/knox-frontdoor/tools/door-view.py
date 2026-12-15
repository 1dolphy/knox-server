#!/usr/bin/env python3
"""Draw a front-door crossing as a timeline (SVG), from the door's `--trace` file.

    python3 -I door-view.py TRACE OUT.svg [--title T] [--note LINE]... [--zoom-ms MS]

Standard library only. Time runs across. There is one lane each for the client, the door,
server A (backend 0) and server B (backend 1). Every Project Zomboid message is a tick:

* above a lane's middle line: client to server (`up`);
* below it: server to client (`down`);
* purple: the door's replayed login packets to the new server (`login-send`);
* orange: that server's replies, which the door kept back (`held`);
* red: client messages dropped while the player had no server (`up-drop`).

Dashed lines mark commands (reset-gaps, prepare, detach, go, switch) and a solid line marks the
switch. Two gaps are shaded:

* red: the gap across the switch, from the last message to the client before it to the first
  after it (the time the player goes without a server update);
* orange: the run's longest gap, if that is another one. It is counted the way the door counts
  it: from the last `cmd reset-gaps` on, between messages to the client.

The panels:

1. the whole run;
2. a zoom on the gap across the switch (or on the longest gap, with no switch);
3. when there was a switch, a zoom on the login on the new server, with every message named;
4. a bar splitting that gap into its parts.

Trace lines (tab-separated): `t_us kind client_port backend pz_id len note`. Lines that start
with `#` are comments, shown under the title. Two kinds exist only in hand-made traces, for runs
the door did not trace:

* `band` draws a lightly filled stretch of a lane. `t_us` is the start; the note is
  `end_us|label`. The backend `-` means the door's lane.
* `gap-known` gives the longest gap from a report. `t_us` is its start; the note is `end_us`.
"""
import sys
from html import escape

NAMES = {0: "Checksum", 1: "Login", 2: "LoginQueueRequest", 3: "LoginQueueDone", 4: "LoadPlayerProfile",
         5: "CreatePlayer", 6: "PlayerConnect", 7: "ConnectedPlayer", 13: "PlayerUpdateReliable",
         14: "PlayerUpdateUnreliable", 39: "ServerMap", 40: "SentChunk", 45: "ZombieList",
         46: "ZombieSimulationUnreliable", 100: "TimeSync", 102: "AccessDenied", 115: "Kicked", 116: "Ping"}
UP, DOWN, LOGIN, HELD, DROP, WAIT = "#2f6fd0", "#1c9a5a", "#8a3fc8", "#e08a00", "#d12c2c", "#8c8c8c"
GAP = "#d12c2c"
W = 1800
LEFT = 150
RIGHT = 40
PW = W - LEFT - RIGHT


def load(path):
    ev, comments = [], []
    for line in open(path, encoding="utf-8", errors="replace"):
        line = line.rstrip("\n")
        if not line:
            continue
        if line.startswith("#"):
            comments.append(line[1:].strip())
            continue
        f = line.split("\t")
        if len(f) < 6:
            continue
        note = f[6] if len(f) > 6 else ""
        b = None if f[3] == "-" else int(f[3])
        ev.append({"t": int(f[0]) / 1000.0, "kind": f[1], "port": int(f[2]), "b": b, "id": int(f[4]), "len": int(f[5]), "note": note})
    ev.sort(key=lambda e: e["t"])
    return ev, comments


def longest_gap(ev):
    """The door's statistic: from the last reset on, the longest stretch between packets to the client."""
    known = [e for e in ev if e["kind"] == "gap-known"]
    if known:
        e = known[-1]
        return e["t"], float(e["note"]) / 1000.0
    resets = [e["t"] for e in ev if e["kind"] == "cmd" and e["note"] == "reset-gaps"]
    r = resets[-1] if resets else None
    downs = [e["t"] for e in ev if e["kind"] == "down"]
    if r is not None:
        before = [t for t in downs if t <= r]
        downs = ([r] if before else []) + [t for t in downs if t > r]
    best = (0.0, None, None)
    for a, b in zip(downs, downs[1:]):
        if b - a > best[0]:
            best = (b - a, a, b)
    return (best[1], best[2]) if best[1] is not None else (None, None)


class Svg:
    def __init__(self):
        self.parts = []

    def add(self, s):
        self.parts.append(s)

    def text(self, x, y, s, size=13, anchor="start", color="#222", weight="normal"):
        self.add(f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" text-anchor="{anchor}" fill="{color}" font-weight="{weight}">{escape(s)}</text>')

    def line(self, x1, y1, x2, y2, color, width=1.0, dash=None, opacity=1.0):
        d = f' stroke-dasharray="{dash}"' if dash else ""
        self.add(f'<line x1="{x1:.2f}" y1="{y1:.1f}" x2="{x2:.2f}" y2="{y2:.1f}" stroke="{color}" stroke-width="{width}" stroke-opacity="{opacity}"{d}/>')

    def rect(self, x, y, w, h, fill, opacity=1.0, stroke=None):
        s = f' stroke="{stroke}"' if stroke else ""
        self.add(f'<rect x="{x:.2f}" y="{y:.1f}" width="{max(w, 0.5):.2f}" height="{h:.1f}" fill="{fill}" fill-opacity="{opacity}"{s}/>')


def lanes_for(ev):
    backs = sorted({e["b"] for e in ev if e["b"] is not None})
    names = [("client", "client"), ("door", "door")]
    for b in backs or [0, 1]:
        names.append((b, "server " + "ABCDEFGH"[b] + f" (backend {b})"))
    return names


def switch_gap(ev):
    """The gap across the last switch: the last message to the client at or before it, and the
    first after it (None, None with no switch)."""
    sw = [e["t"] for e in ev if e["kind"] == "switch"]
    if not sw:
        return None, None
    ts = sw[-1]
    downs = [e["t"] for e in ev if e["kind"] == "down"]
    before = [t for t in downs if t < ts]
    after = [t for t in downs if t >= ts]
    if not before or not after:
        return None, None
    return before[-1], after[0]


def panel(svg, ev, t0, t1, y, lane_h, lanes, title, gaps, detail, names=False):
    """One timeline panel; returns its bottom y."""
    span = max(t1 - t0, 1e-6)

    def X(t):
        return LEFT + (t - t0) / span * PW

    svg.text(LEFT, y + 14, title, size=15, weight="bold")
    y += 40
    top = y
    idx = {key: i for i, (key, _) in enumerate(lanes)}
    for i, (key, label) in enumerate(lanes):
        ly = y + i * lane_h
        svg.rect(LEFT, ly, PW, lane_h, "#f6f6f6" if i % 2 == 0 else "#ffffff")
        svg.line(LEFT, ly + lane_h / 2, LEFT + PW, ly + lane_h / 2, "#cfcfcf")
        svg.text(LEFT - 8, ly + lane_h / 2 + 4, label, size=12, anchor="end")
    bottom = y + len(lanes) * lane_h
    # The longest gap first, under the ticks.
    for (ga, gb, label, color) in gaps:
        if ga is None or not (gb > t0 and ga < t1):
            continue
        a, b = max(ga, t0), min(gb, t1)
        svg.rect(X(a), top, X(b) - X(a), bottom - top, color, opacity=0.13, stroke=color)
        svg.text((X(a) + X(b)) / 2, top - 4, f"{label} {gb - ga:.0f} ms", size=12, anchor="middle", color=color, weight="bold")
    # Bands (hand-made traces).
    for e in ev:
        if e["kind"] != "band":
            continue
        end_s, _, label = e["note"].partition("|")
        a, b = max(e["t"], t0), min(float(end_s) / 1000.0, t1)
        if b <= a:
            continue
        li = idx.get("door" if e["b"] is None else e["b"])
        if li is None:
            continue
        ly = y + li * lane_h
        svg.rect(X(a), ly + 4, X(b) - X(a), lane_h - 8, "#9db8e0", opacity=0.45)
        if X(b) - X(a) > 6.2 * len(label):
            svg.text(X(a) + 4, ly + lane_h / 2 + 4, label, size=11, color="#1d3c6e")

    def tick(lane, t, half, color, w=1.0, full=False):
        li = idx.get(lane)
        if li is None or not (t0 <= t <= t1):
            return
        ly = y + li * lane_h
        x = X(t)
        if full:
            svg.line(x, ly + 3, x, ly + lane_h - 3, color, w)
        elif half == "up":
            svg.line(x, ly + 4, x, ly + lane_h / 2, color, w)
        else:
            svg.line(x, ly + lane_h / 2, x, ly + lane_h - 4, color, w)

    tw = 1.4 if detail else 0.6
    for e in ev:
        k, t, b = e["kind"], e["t"], e["b"]
        if k == "up":
            tick("client", t, "up", UP, tw)
            tick(b, t, "up", UP, tw)
        elif k == "down":
            tick(b, t, "down", DOWN, tw)
            tick("client", t, "down", DOWN, tw)
        elif k == "up-wait":
            tick("door", t, "up", WAIT, tw)
        elif k == "up-drop":
            tick("client", t, "up", DROP, tw * 1.5)
            tick("door", t, None, DROP, tw * 1.5, full=True)
        elif k == "login-send":
            tick("door", t, "up", LOGIN, tw * 1.5)
            tick(b, t, "up", LOGIN, tw * 1.5)
        elif k == "held":
            tick(b, t, "down", HELD, tw * 1.5)
            tick("door", t, "down", HELD, tw * 1.5)
        elif k in ("close", "closed", "rak-up") and b in idx and t0 <= t <= t1:
            ly = y + idx[b] * lane_h + lane_h / 2
            x = X(t)
            if k == "rak-up":
                svg.add(f'<path d="M{x:.1f},{ly - 6:.1f} L{x + 6:.1f},{ly:.1f} L{x:.1f},{ly + 6:.1f} L{x - 6:.1f},{ly:.1f} Z" fill="#333"/>')
            else:
                svg.line(x - 5, ly - 5, x + 5, ly + 5, "#333", 2)
                svg.line(x - 5, ly + 5, x + 5, ly - 5, "#333", 2)
    # Every login message named, and the door's login steps, in the login zoom only.
    if names:
        rows = {"login-send": 0, "held": 0}
        for e in ev:
            if e["kind"] in ("login-send", "held") and t0 <= e["t"] <= t1:
                li = idx.get(e["b"])
                if li is None:
                    continue
                k = e["kind"]
                r = rows[k] % 4
                rows[k] += 1
                base = y + li * lane_h + (12 if k == "login-send" else lane_h / 2 + 13)
                nm = NAMES.get(e["id"], f"id {e['id']}")
                svg.text(X(e["t"]) + 3, base + r * 11, f"{nm} ({e['len']} B)", size=10, color=LOGIN if k == "login-send" else HELD)
            elif e["kind"] == "step" and t0 <= e["t"] <= t1:
                svg.text(X(e["t"]) + 3, y + idx["door"] * lane_h + lane_h - 8, "→ " + e["note"], size=10, color="#444")
    # Commands and the switch, across every lane.
    labels = []
    for e in ev:
        if not (t0 <= e["t"] <= t1):
            continue
        if e["kind"] == "cmd":
            x = X(e["t"])
            svg.line(x, top - 2, x, bottom + 2, "#444", 1.2, dash="5,3")
            what = {"switch": "switch command", "detach": "detach command"}.get(e["note"], e["note"])
            labels.append((x, f"{what} {e['t'] / 1000:.3f} s"))
        elif e["kind"] == "switch":
            x = X(e["t"])
            svg.line(x, top - 2, x, bottom + 2, "#000", 2)
            labels.append((x, f"switched {e['t'] / 1000:.3f} s"))
    last_x = -1e9
    level = 0
    for x, s in sorted(labels):
        level = level + 1 if x - last_x < 150 else 0
        svg.text(x + 3, bottom + 14 + 12 * level, s, size=11, color="#222")
        last_x = x
    # The time axis.
    ay = bottom + 16 + 12 * 3
    svg.line(LEFT, ay, LEFT + PW, ay, "#555")
    step = nice_step(span / 12)
    t = (t0 // step + 1) * step
    while t < t1:
        x = X(t)
        svg.line(x, ay, x, ay + 5, "#555")
        svg.text(x, ay + 17, fmt_t(t, step), size=11, anchor="middle", color="#555")
        t += step
    svg.text(LEFT + PW, ay + 32, "time from the door's start", size=11, anchor="end", color="#555")
    return ay + 40


def nice_step(raw):
    for s in (1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000, 50000, 100000):
        if s >= raw:
            return float(s)
    return 200000.0


def fmt_t(t, step):
    return f"{t / 1000:.0f} s" if step >= 1000 else (f"{t / 1000:.1f} s" if step >= 100 else f"{t / 1000:.3f} s")


def breakdown(svg, ev, gap, y):
    """Where the longest gap comes from: its parts between the door's own events."""
    if gap[0] is None:
        return y
    a, b = gap
    marks = [(a, "the last message to the client before the gap")]
    cmd_labels = {
        "detach": "detach: the door closes A's session (A saves the player)",
        "switch": "switch command: the door starts logging in on B",
        "prepare": "prepare: the door starts logging in on B, to the hold",
        "go": "go: the row is in B; the door sends LoadPlayerProfile",
    }
    for e in ev:
        if a <= e["t"] <= b:
            if e["kind"] == "cmd" and e["note"] in cmd_labels:
                marks.append((e["t"], cmd_labels[e["note"]]))
            elif e["kind"] == "rak-up":
                marks.append((e["t"], "RakNet connected to the new server"))
            elif e["kind"] == "step" and e["note"] == "Held":
                marks.append((e["t"], "B's login queue answered: held until go"))
            elif e["kind"] == "switch":
                marks.append((e["t"], "switched: B's ConnectedPlayer; the client's traffic goes to B"))
    marks.append((b, "the first message to the client after the gap"))
    marks.sort(key=lambda m: m[0])
    svg.text(LEFT, y + 14, f"Where the {b - a:.0f} ms gap comes from (the door's own events inside it)", size=15, weight="bold")
    y += 26
    colors = ["#c9d6ea", "#f2c9a0", "#d9c2ee", "#bfe3cf", "#eee1a8", "#e7b9b9"]
    total = max(b - a, 1e-6)
    x = LEFT
    for i, ((ta, la), (tb, _)) in enumerate(zip(marks, marks[1:])):
        w = (tb - ta) / total * PW
        svg.rect(x, y, w, 34, colors[i % len(colors)], stroke="#777")
        if w > 40:
            svg.text(x + w / 2, y + 22, f"{tb - ta:.0f} ms", size=13, anchor="middle", weight="bold")
        x += w
    y += 50
    for i, ((ta, la), (tb, _)) in enumerate(zip(marks, marks[1:])):
        if tb - ta < 0.05:
            continue
        svg.rect(LEFT, y - 10, 12, 12, colors[i % len(colors)], stroke="#777")
        svg.text(LEFT + 18, y, f"{tb - ta:7.1f} ms  from {la}  ({ta / 1000:.3f} s)", size=12)
        y += 17
    held = sum(1 for e in ev if e["kind"] == "held" and a <= e["t"] <= b)
    drop = sum(1 for e in ev if e["kind"] == "up-drop" and a <= e["t"] <= b)
    sends = sum(1 for e in ev if e["kind"] == "login-send" and a <= e["t"] <= b)
    if held or drop or sends:
        svg.text(LEFT, y + 4, f"inside the gap: {sends} login packets replayed to B, {held} of B's replies held back, {drop} client messages dropped while detached", size=12)
        y += 20
    return y + 10


def legend(svg, y):
    items = [(UP, "client to server (up)"), (DOWN, "server to client (down)"), (LOGIN, "login replayed to the new server"),
             (HELD, "new server's reply, held back"), (DROP, "client message dropped (detached)"), (WAIT, "client message waiting for its server")]
    x = LEFT
    for c, s in items:
        svg.line(x, y - 10, x, y + 2, c, 3)
        svg.text(x + 8, y, s, size=12)
        x += 232
    svg.text(x, y, "◆ RakNet up  ✕ closed", size=12)
    return y + 20


def main(argv):
    if len(argv) < 3:
        print(__doc__)
        return 2
    trace, out = argv[1], argv[2]
    title, notes, zoom_ms = "front door crossing", [], None
    i = 3
    while i < len(argv):
        if argv[i] == "--title":
            title = argv[i + 1]
            i += 2
        elif argv[i] == "--note":
            notes.append(argv[i + 1])
            i += 2
        elif argv[i] == "--zoom-ms":
            zoom_ms = float(argv[i + 1])
            i += 2
        else:
            print(f"unknown argument {argv[i]!r}")
            return 2
    ev, comments = load(trace)
    if not ev:
        print("no events in", trace)
        return 1
    lanes = lanes_for(ev)
    gap = longest_gap(ev)
    sgap = switch_gap(ev)
    gaps = []
    if sgap[0] is not None:
        gaps.append((sgap[0], sgap[1], "across the switch, no server update for", GAP))
    if gap[0] is not None and (sgap[0] is None or abs(gap[0] - sgap[0]) > 0.5 or abs(gap[1] - sgap[1]) > 0.5):
        gaps.append((gap[0], gap[1], "the run's longest server-to-client gap" if sgap[0] is not None else "longest server-to-client gap", "#e08a00" if sgap[0] is not None else GAP))
    focus = sgap if sgap[0] is not None else gap
    svg = Svg()
    y = 30
    svg.text(LEFT, y, title, size=20, weight="bold")
    y += 22
    for s in notes + comments:
        svg.text(LEFT, y, s, size=12, color="#444")
        y += 16
    y += 10
    ends = [e["t"] for e in ev] + [float(e["note"].partition("|")[0]) / 1000.0 for e in ev if e["kind"] == "band"]
    t0, t1 = min(e["t"] for e in ev), max(ends)
    pad = (t1 - t0) * 0.01
    y = panel(svg, ev, t0 - pad, t1 + pad, y + 18, 46, lanes, "The whole run", gaps, False)
    if focus[0] is not None:
        g = focus[1] - focus[0]
        m = zoom_ms if zoom_ms is not None else max(250.0, g * 0.6)
        what = "the gap across the switch" if focus is sgap else "the longest gap"
        y = panel(svg, ev, focus[0] - m, focus[1] + m, y + 26, 74, lanes, f"Zoom on {what} ({focus[0] / 1000:.3f} to {focus[1] / 1000:.3f} s)", gaps, True)
    sw = [e for e in ev if e["kind"] == "switch"]
    if sw and any(e["kind"] in ("login-send", "held") for e in ev):
        ts = sw[-1]["t"]
        cmds = [e["t"] for e in ev if e["kind"] == "cmd" and e["note"] in ("switch", "prepare") and e["t"] <= ts]
        tc = cmds[-1] if cmds else ts - 50.0
        d = max(ts - tc, 1.0)
        y = panel(svg, ev, tc - max(10.0, 0.1 * d), ts + max(30.0, 0.35 * d), y + 26, 120, lanes,
                  f"Zoom on the login on the new server ({d:.0f} ms from the switch or prepare command to the switch)", gaps, True, names=True)
    if focus[0] is not None:
        y = breakdown(svg, ev, focus, y + 6)
    y = legend(svg, y + 8)
    h = y + 20
    with open(out, "w", encoding="utf-8") as f:
        # No fixed width or height: the picture scales to its viewer (and qlmanage renders it
        # whole instead of cropping it).
        f.write(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {h:.0f}" font-family="Helvetica, Arial, sans-serif">\n')
        f.write(f'<rect width="{W}" height="{h:.0f}" fill="#ffffff"/>\n')
        f.write("\n".join(svg.parts))
        f.write("\n</svg>\n")
    gtxt = f"{gap[1] - gap[0]:.0f} ms from {gap[0] / 1000:.3f} s" if gap[0] is not None else "none"
    stxt = f"{sgap[1] - sgap[0]:.0f} ms from {sgap[0] / 1000:.3f} s" if sgap[0] is not None else "no switch"
    print(f"door-view: {len(ev)} events, across the switch {stxt}, longest server-to-client gap {gtxt} -> {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
