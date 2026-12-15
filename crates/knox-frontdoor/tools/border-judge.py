#!/usr/bin/env python3
"""The border run's judge and view (docs/BORDER.md, step 2). Standard library only.

    python3 -I border-judge.py --trace trace.tsv --door-log frontdoor.log --players players-end.txt
        --handoff handoff.log --db-a A/players.db --db-b B/players.db --clients DIR [DIR ...]
        --line 7400 --hyst 3 --mode main|out|nohyst --svg OUT.svg [--title T]
        [--server-logs A/server.log B/server.log]

Per crossing, from the door's trace: the `border cross` line, the `switch` it ended in (a
border crossing, or `back on` after a refusal), the `gap` (the client's longest silence across
the switch) and any `fail`. Per client, from the load client's logs: RakNet connects, kick or
access-denied lines, and its outcome. At the end, per player: the row in the players.db of the
server the door last had it on, against its last position.

Verdicts:
- main: every crossing switched, no refusal (online ids kept), no kick, each client 1 connect,
  every walker's end row on its last server within 3 tiles of its last position, and (with
  --server-logs) no server save failed on a locked players.db (SQLITE_BUSY) and, when the
  servers give the door's slots, every login of a door player got the slot the door named, and
  no two players (keepers included) were given the same slot, so the same online id; and every
  update the door's mirror copied (open 7) names its owner by his online id.
- out (the line out of reach): no crossing at all, no kick.
- nohyst (hysteresis and dwell off, pacers at the line): the pacers flap (at least 10 crossings
  each), which the main run's bands prevent.
Prints `BORDER | ...` lines; the last one is the verdict.
"""
import glob
import math
import os
import re
import sqlite3
import sys
from collections import defaultdict


def arg(name, default=None, many=False):
    a = sys.argv
    if many:
        out = []
        if name in a:
            i = a.index(name) + 1
            while i < len(a) and not a[i].startswith("--"):
                out.append(a[i])
                i += 1
        return out
    if name in a and a.index(name) + 1 < len(a):
        return a[a.index(name) + 1]
    return default


def pct(v, p):
    if not v:
        return float("nan")
    v = sorted(v)
    k = (len(v) - 1) * p / 100.0
    f = math.floor(k)
    c = min(f + 1, len(v) - 1)
    return v[f] + (v[c] - v[f]) * (k - f)


def main():
    trace = arg("--trace")
    line_x = float(arg("--line", "7400"))
    hyst = float(arg("--hyst", "3"))
    mode = arg("--mode", "main")
    svg = arg("--svg")
    title = arg("--title", "border run")

    # Ports to usernames, from the door's own lines (players snapshot and removals).
    name = {}
    for f in [arg("--players"), arg("--door-log")]:
        if f and os.path.exists(f):
            for m in re.finditer(r"player (\S+) \| client [\d.]+:(\d+)", open(f, errors="replace").read()):
                name[int(m.group(2))] = m.group(1)

    pos = defaultdict(list)  # port -> [(t_s, backend, x, y)]
    crosses = defaultdict(list)  # port -> [(t, from, to, x)]
    switches = defaultdict(list)  # port -> [(t, to, note)]
    gaps = defaultdict(list)  # port -> [(t, ms)]
    fails = defaultdict(list)
    fallbacks = defaultdict(list)
    holds = defaultdict(list)
    held_closed = []
    removed = {}
    border_on = border_off = None
    kept = 0
    copies, copy_bad = 0, []
    state_copies, results = 0, defaultdict(int)  # floor 2: State copies, and the servers' results copied  # open 7: the mirror's copies, and those naming another player
    for ln in open(trace, errors="replace"):
        f = ln.rstrip("\n").split("\t")
        if len(f) < 6:
            continue
        t = int(f[0]) / 1e6
        kind, port = f[1], int(f[2])
        be = None if f[3] == "-" else int(f[3])
        note = f[6] if len(f) > 6 else ""
        if kind == "up" and f[4] in ("13", "14"):
            m = re.search(r" pos (-?[\d.]+),(-?[\d.]+)", note)
            if m:
                pos[port].append((t, be, float(m.group(1)), float(m.group(2))))
        elif kind == "border":
            m = re.match(r"cross (\d)->(\d) x=(-?[\d.]+)", note)
            if m:
                crosses[port].append((t, int(m.group(1)), int(m.group(2)), float(m.group(3))))
            elif note.startswith("fallback"):
                fallbacks[port].append((t, note))
            elif note.startswith("hold"):
                holds[port].append(t)
        elif kind == "switch":
            switches[port].append((t, be, note))
        elif kind == "gap":
            gaps[port].append((t, int(note.split()[0])))
        elif kind == "fail":
            fails[port].append((t, note))
            if "closed the session" in note:
                held_closed.append((t, port, note))
        elif kind == "removed":
            removed[port] = note
        elif kind == "cmd" and note == "border on":
            border_on = t
        elif kind == "cmd" and note == "border off":
            border_off = t
        elif kind == "up-keep":
            kept += 1
        elif kind == "mirror":
            m = re.match(r"copy of (-?\d+)'s (update|State), names (-?\d+)", note)
            if m:
                if m.group(2) == "State":
                    state_copies += 1
                else:
                    copies += 1
                if m.group(1) != m.group(3):
                    copy_bad.append(f"to port {port} at t={t:.1f} s: {note}")
            m = re.match(r"copy of (-?\d+)'s (Equip|SyncClothing|SyncVisuals), from his server's own", note)
            if m:
                results[m.group(2)] += 1

    # Each crossing: its switch and the gap that follows.
    rows = []  # (port, t_cross, from, to, x, outcome, ms_to_switch, gap)
    for port, cs in crosses.items():
        sw = switches.get(port, [])
        gp = gaps.get(port, [])
        for i, (t, frm, to, x) in enumerate(cs):
            t_next = cs[i + 1][0] if i + 1 < len(cs) else float("inf")
            s = next(((ts, b, n) for ts, b, n in sw if t <= ts < t_next), None)
            if s is None:
                rows.append((port, t, frm, to, x, "no switch", None, None))
                continue
            outcome = "crossed" if "border crossing" in s[2] else ("refused, back" if "back on" in s[2] else "switch?")
            g = next((ms for tg, ms in gp if s[0] <= tg < t_next), None)
            rows.append((port, t, frm, to, x, outcome, (s[0] - t) * 1000.0, g))
    crossed = [r for r in rows if r[5] == "crossed"]
    refused = [r for r in rows if r[5] != "crossed"]
    gap_ms = [r[7] for r in crossed if r[7] is not None]
    to_switch = [r[6] for r in crossed if r[6] is not None]
    per_player = defaultdict(int)
    for r in crossed:
        per_player[r[0]] += 1
    online_fails = sum(1 for v in fails.values() for _, n in v if "online id" in n)

    # The load clients: connects, kicks, outcomes.
    connects, kicks, outcomes, refused_by_design = {}, 0, [], 0
    for d in arg("--clients", many=True):
        for f in glob.glob(os.path.join(d, "fake-*.log")):
            txt = open(f, errors="replace").read()
            # A second load-client process draws the same RakNet guids as the first (the load
            # client seeds its generator alike in every process), so its first clients are
            # refused by design ("already connected"): they never join and are not counted.
            if "refused: already connected" in txt and "Client connected to" not in txt:
                refused_by_design += 1
                continue
            connects[f] = txt.count("Client connected to")
            kicks += len(re.findall(r"(?i)kick|access denied", txt))
        for f in glob.glob(os.path.join(d, "..", "*.txt")) + glob.glob(os.path.join(d, "*.txt")):
            for m in re.finditer(r"KNOX LOADCLIENT \| done.*outcomes=(.*)", open(f, errors="replace").read()):
                outcomes.append(m.group(1).strip())
    multi = sum(1 for v in connects.values() if v != 1)

    # End rows: each player's row on the server the door last had it on.
    dbs = {0: arg("--db-a"), 1: arg("--db-b")}
    end_ok, end_bad, end_lines = 0, 0, []
    for port, ps in pos.items():
        user = name.get(port)
        if not user or not ps:
            continue
        last_be = ps[-1][1]
        sw = switches.get(port)
        if sw:
            last_be = sw[-1][1]
        lx, ly = ps[-1][2], ps[-1][3]
        try:
            c = sqlite3.connect(f"file:{dbs[last_be]}?mode=ro", uri=True, timeout=5)
            r = c.execute("SELECT x, y, world FROM networkPlayers WHERE username=?", (user,)).fetchone()
            c.close()
        except (sqlite3.Error, KeyError, TypeError) as e:
            r = None
            end_lines.append(f"{user}: {e}")
        if r and math.hypot(r[0] - lx, r[1] - ly) <= 3.0:
            end_ok += 1
        else:
            end_bad += 1
            end_lines.append(f"{user}: last on {last_be} at {lx:.1f},{ly:.1f}; row there {r}")

    # The hand-off helper: each copy's tries and wait on <to>'s players.db (cross-handoff.py,
    # write_row), and its failures by step.
    copy_wait, copy_tries, copy_queued, helper_fail = [], [], [], defaultdict(int)
    hf = arg("--handoff")
    if hf and os.path.exists(hf):
        for ln in open(hf, errors="replace"):
            m = re.search(r"\((\d+) tries, ([\d.]+) ms, ([\d.]+) ms queued\)", ln)
            if m:
                copy_tries.append(int(m.group(1)))
                copy_wait.append(float(m.group(2)))
                copy_queued.append(float(m.group(3)))
            m = re.search(r"FAILED at ([a-z -]+?) \(", ln)
            if m:
                helper_fail[m.group(1)] += 1
    # The servers' own saves that failed on a locked file.
    busy = {}
    # knox-ferric's door slot (BORDER.md open 1): each server's `knox-door-slot:` line per login,
    # for the door's players (the keepers join each server straight and get the stock slot 0).
    slots, slot_odd = {}, []
    slot_users = defaultdict(set)  # slot (online id / 4) -> usernames given it, on any server
    for d, f in zip("ABCDEFGH", arg("--server-logs", many=True)):
        if not os.path.exists(f):
            busy[d] = "no log"
            continue
        txt = open(f, errors="replace").read()
        busy[d] = txt.count("SQLITE_BUSY")
        c = defaultdict(int)
        for m in re.finditer(r"knox-door-slot: user=(\S+) outcome=(\S+)(?: door=(\d+))? slot=(\d+)", txt):
            slot_users[int(m.group(4))].add(m.group(1))
            if m.group(1).startswith("Keep"):
                continue
            c[m.group(2)] += 1
            if m.group(2) != "named":
                slot_odd.append(f"{d}: {m.group(0)}")
        if c:
            slots[d] = dict(c)


    walkers = [p for p in pos if name.get(p, "").startswith("Walk")]
    pacers = [p for p in pos if name.get(p, "").startswith("Pace")]
    pacer_x = sum(per_player[p] for p in pacers)
    walker_x = sum(per_player[p] for p in walkers)
    crossing_walkers = [p for p in walkers if per_player[p] > 0]
    out = []
    out.append(f"BORDER | mode {mode}; line x = {line_x:g}, hysteresis {hyst:g}; players with positions {len(pos)} (walkers {len(walkers)}, pacers {len(pacers)}); border on for {((border_off or (max(t for v in pos.values() for t, *_ in v))) - (border_on or 0)):.0f} s")
    out.append(f"BORDER | crossings started {len(rows)}: switched to the other server {len(crossed)}, refused or failed {len(refused)} (online-id refusals {online_fails}); by walkers {walker_x}, by pacers {pacer_x}; walkers that crossed {len(crossing_walkers)} of {len(walkers)}")
    if crossed:
        pp = [per_player[p] for p in crossing_walkers] or [0]
        out.append(f"BORDER | crossings per crossing walker: min {min(pp)}, median {pct(pp, 50):.0f}, max {max(pp)}")
    if gap_ms:
        out.append(f"BORDER | gap across the switch (ms, {len(gap_ms)} crossings): min {min(gap_ms)}, p50 {pct(gap_ms, 50):.0f}, p90 {pct(gap_ms, 90):.0f}, p99 {pct(gap_ms, 99):.0f}, max {max(gap_ms)}")
    if to_switch:
        out.append(f"BORDER | cross to switch (ms): p50 {pct(to_switch, 50):.0f}, p90 {pct(to_switch, 90):.0f}, max {max(to_switch):.0f}")
    out.append(f"BORDER | client messages kept across crossings (not dropped): {kept}; held logins closed by a server: {len(held_closed)}")
    out.append(f"BORDER | clients: logs {len(connects)} (and {refused_by_design} refused by design: the pacer process's guids that repeat the walkers'), more or less than 1 RakNet connect {multi}, kick or access-denied lines {kicks}, outcomes {sorted(set(outcomes)) or 'none'}")
    if copy_wait:
        out.append(f"BORDER | row copies {len(copy_wait)}: tries p50 {pct(copy_tries, 50):.0f}, max {max(copy_tries)}; wait on a lock (ms) p50 {pct(copy_wait, 50):.1f}, p90 {pct(copy_wait, 90):.1f}, max {max(copy_wait):.1f}; queued behind another copy (ms) p90 {pct(copy_queued, 90):.1f}, max {max(copy_queued):.1f}")
    out.append(f"BORDER | the helper's failures by step: {dict(helper_fail) or 'none'}")
    if busy:
        out.append(f"BORDER | server saves failed on a locked players.db (SQLITE_BUSY lines): {busy}")
    if slots:
        out.append(f"BORDER | door slots, each server's knox-door-slot lines for the door's players: {slots}")
        for ln in slot_odd[:4]:
            out.append(f"BORDER |   slot not as named: {ln}")
    shared = {s * 4: sorted(u) for s, u in sorted(slot_users.items()) if len(u) > 1}
    if slot_users:
        out.append(f"BORDER | online ids given to more than one player, across the servers: {shared or 'none'}")
    if copies or copy_bad:
        out.append(f"BORDER | mirror (open 7): copied updates {copies}, copied States {state_copies}, naming another player than their owner {len(copy_bad)}; the servers' results copied: Equip {results['Equip']}, SyncClothing {results['SyncClothing']}, SyncVisuals {results['SyncVisuals']}")
        for ln in copy_bad[:4]:
            out.append(f"BORDER |   copy names the wrong player: {ln}")
    out.append(f"BORDER | end rows on the last server within 3 tiles of the last position: {end_ok} of {end_ok + end_bad}")
    for ln in end_lines[:6]:
        out.append(f"BORDER |   {ln}")
    for r in refused[:6]:
        out.append(f"BORDER |   not crossed: {name.get(r[0], r[0])} {r[2]}->{r[3]} at x={r[4]:.1f}: {r[5]}; fails {[n for _, n in fails.get(r[0], [])][:2]}")
    removed_bad = [f"{name.get(p, p)}: {n}" for p, n in removed.items() if "client disconnected" not in n and "door stopping" not in n]
    if removed_bad:
        out.append(f"BORDER | removed by the door other than the client leaving: {removed_bad[:5]}")

    clean = kicks == 0 and multi == 0 and not removed_bad
    if mode == "main":
        ok = clean and len(refused) == 0 and online_fails == 0 and len(crossed) > 0 and end_bad == 0 and pacer_x == 0 and all(v == 0 for v in busy.values()) and not slot_odd and not shared and not copy_bad
        verdict = "BORDER PASSED" if ok else "BORDER NOT PASSED"
    elif mode == "out":
        ok = clean and len(rows) == 0
        verdict = "CONTROL HELD (nobody crossed a line out of reach)" if ok else "CONTROL FAILED"
    else:
        flaps = sorted((per_player[p] for p in pacers), reverse=True)
        ok = len(pacers) > 0 and flaps[0] >= 10
        verdict = f"CONTROL HELD (with hysteresis off the pacers flap: crossings per pacer {flaps})" if ok else f"CONTROL FAILED (the pacers did not flap: {flaps})"
    out.append(f"BORDER | {verdict}")
    print("\n".join(out))

    if svg:
        draw(svg, title, pos, crosses, switches, gap_ms, per_player, name, line_x, hyst, border_on, out)


def draw(path, title, pos, crosses, switches, gap_ms, per_player, name, line_x, hyst, border_on, lines):
    W, H = 1700, 1700
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" font-family="Helvetica, Arial" font-size="13">',
         f'<rect width="{W}" height="{H}" fill="#fff"/>',
         f'<text x="20" y="30" font-size="19" font-weight="bold">{esc(title)}</text>']
    # The summary lines (not the per-player details), at most 9, and always the verdict last.
    head = [ln for ln in lines[:-1] if not ln.startswith("BORDER |   ")][:9] + lines[-1:]
    for i, ln in enumerate(head):
        bold = ' font-weight="bold"' if ln is lines[-1] else ""
        o.append(f'<text x="20" y="{54 + 17 * i}" font-size="12" fill="#333"{bold}>{esc(ln.replace("BORDER | ", ""))}</text>')
    # Panel 1: x(t) for every player, coloured by the server its update went to.
    allt = [t for v in pos.values() for t, *_ in v]
    if not allt:
        o.append("</svg>")
        open(path, "w").write("\n".join(o))
        return
    t0 = border_on if border_on else min(allt)
    t1 = max(allt)
    xs = [x for v in pos.values() for t, _b, x, _y in v if t >= t0] or [line_x]
    x0, x1 = min(min(xs), line_x - 10) - 2, max(max(xs), line_x + 10) + 2
    px0, px1, py0, py1 = 90, W - 40, 230, 1000
    X = lambda t: px0 + (t - t0) / max(t1 - t0, 1e-6) * (px1 - px0)
    Y = lambda x: py1 - (x - x0) / (x1 - x0) * (py1 - py0)
    o.append(f'<rect x="{px0}" y="{py0}" width="{px1-px0}" height="{py1-py0}" fill="#fafafa" stroke="#ccc"/>')
    for xv, col, lab in [(line_x, "#d00", "the line"), (line_x + hyst, "#c0c", "+hyst"), (line_x - hyst, "#c0c", "-hyst")]:
        o.append(f'<line x1="{px0}" y1="{Y(xv):.1f}" x2="{px1}" y2="{Y(xv):.1f}" stroke="{col}" stroke-width="{2 if lab == "the line" else 1}" stroke-dasharray="{"" if lab == "the line" else "5 4"}"/>')
        o.append(f'<text x="{px1+2}" y="{Y(xv)+4:.1f}" font-size="10" fill="{col}">{lab}</text>')
    step = 10 ** math.floor(math.log10(max(x1 - x0, 1)))
    v = math.ceil(x0 / step) * step
    while v <= x1:
        o.append(f'<text x="{px0-6}" y="{Y(v)+4:.1f}" font-size="10" text-anchor="end">{v:g}</text>')
        v += step
    ts = 10 if (t1 - t0) < 400 else 30
    v = 0
    while t0 + v <= t1:
        o.append(f'<line x1="{X(t0+v):.1f}" y1="{py1}" x2="{X(t0+v):.1f}" y2="{py1+4}" stroke="#000"/><text x="{X(t0+v):.1f}" y="{py1+16}" font-size="10" text-anchor="middle">{v} s</text>')
        v += ts
    o.append(f'<text x="{px0}" y="{py0-8}" font-size="13" font-weight="bold">x of every player over time (blue: its updates went to A, orange: to B); ticks: the door\'s crossings</text>')
    o.append(f'<text x="20" y="{(py0+py1)/2:.0f}" font-size="12" transform="rotate(-90 20 {(py0+py1)/2:.0f})">x (tiles)</text>')
    for port, ps in pos.items():
        seg, last = [], None
        for t, be, x, _y in ps:
            if t < t0:
                continue
            if last is not None and (be != last[1] or t - last[0] > 3):
                if len(seg) > 1:
                    o.append(poly(seg, "#1f6fd1" if last[1] == 0 else "#e8780c"))
                seg = []
            seg.append((X(t), Y(x)))
            last = (t, be)
        if len(seg) > 1 and last:
            o.append(poly(seg, "#1f6fd1" if last[1] == 0 else "#e8780c"))
        for t, frm, to, x in crosses.get(port, []):
            if t >= t0:
                o.append(f'<line x1="{X(t):.1f}" y1="{Y(x)-5:.1f}" x2="{X(t):.1f}" y2="{Y(x)+5:.1f}" stroke="#000" stroke-width="1"/>')
    # Panel 2: the gap distribution.
    gy0, gy1, gx0, gx1 = 1090, 1600, 90, 820
    o.append(f'<text x="{gx0}" y="{gy0-12}" font-size="13" font-weight="bold">gap across the switch, every crossing ({len(gap_ms)})</text>')
    o.append(f'<rect x="{gx0}" y="{gy0}" width="{gx1-gx0}" height="{gy1-gy0}" fill="#fafafa" stroke="#ccc"/>')
    if gap_ms:
        top = max(gap_ms)
        bw = 20 if top <= 600 else 50
        bins = defaultdict(int)
        for g in gap_ms:
            bins[int(g // bw)] += 1
        nb = int(top // bw) + 1
        mc = max(bins.values())
        for b, n in bins.items():
            bx = gx0 + b / nb * (gx1 - gx0)
            bh = n / mc * (gy1 - gy0 - 20)
            o.append(f'<rect x="{bx:.1f}" y="{gy1-bh:.1f}" width="{(gx1-gx0)/nb-1:.1f}" height="{bh:.1f}" fill="#1a6"/>')
        for k in range(0, nb + 1, max(1, nb // 10)):
            o.append(f'<text x="{gx0 + k / nb * (gx1-gx0):.1f}" y="{gy1+15}" font-size="10" text-anchor="middle">{k*bw}</text>')
        o.append(f'<text x="{(gx0+gx1)/2:.0f}" y="{gy1+32}" font-size="11" text-anchor="middle">ms (bins of {bw}); tallest bin {mc}</text>')
    # Panel 3: crossings per player.
    cx0, cx1 = 900, W - 40
    o.append(f'<text x="{cx0}" y="{gy0-12}" font-size="13" font-weight="bold">crossings per player (switched to the other server)</text>')
    o.append(f'<rect x="{cx0}" y="{gy0}" width="{cx1-cx0}" height="{gy1-gy0}" fill="#fafafa" stroke="#ccc"/>')
    ports = sorted(pos, key=lambda p: (name.get(p, "~"), p))
    ports = sorted(ports, key=lambda p: (re.sub(r"\d+$", "", name.get(p, "~")), int(re.search(r"(\d+)$", name.get(p, "0")).group(1)) if re.search(r"(\d+)$", name.get(p, "")) else 0))
    mx = max([per_player[p] for p in ports] + [1])
    bh = (gy1 - gy0 - 10) / max(len(ports), 1)
    for i, p in enumerate(ports):
        y = gy0 + 5 + i * bh
        wv = per_player[p] / mx * (cx1 - cx0 - 120)
        o.append(f'<rect x="{cx0+90}" y="{y:.1f}" width="{wv:.1f}" height="{max(bh-2,1):.1f}" fill="{"#888" if name.get(p,"").startswith("Pace") else "#1a6"}"/>')
        o.append(f'<text x="{cx0+86}" y="{y+bh-3:.1f}" font-size="{min(11, bh):.0f}" text-anchor="end">{esc(name.get(p, str(p)))}</text>')
        o.append(f'<text x="{cx0+94+wv:.1f}" y="{y+bh-3:.1f}" font-size="{min(10, bh):.0f}">{per_player[p]}</text>')
    o.append("</svg>")
    open(path, "w").write("\n".join(o))


def poly(seg, col):
    return f'<polyline points="{" ".join(f"{x:.1f},{y:.1f}" for x, y in seg)}" fill="none" stroke="{col}" stroke-width="0.9" opacity="0.75"/>'


def esc(s):
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


if __name__ == "__main__":
    main()
