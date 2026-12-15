#!/usr/bin/env python3
"""What the load clients themselves saw in each border run, side by side: the same 24 walkers and
12 pacers straight to one server (KNOX_LAYERS_BORDER_MODE=direct), through the door with no
crossing, and through the door with crossings. For NOTE-frontdoor-vs-one-server.md (the release
gate, section 6). Standard library only.

    python3 -I client-compare.py LABEL=KEEP_DIR [LABEL=KEEP_DIR ...] [--svg OUT.svg] [--title T]

From each keep dir (`layers.sh cross` with KNOX_LAYERS_CROSS_BORDER=1):
- client/walk.txt and client/pace.txt, the load client's 10 s lines: lost_back, nakd_in, resends,
  late_in (summed over the lines with every player in the world), the rtt buckets, and its
  `gap` lines (each player's longest silence from its server);
- client/*/fake-N.log, each player's summary line: messages and bytes in, other players' updates
  seen, its own updates sent, decode errors, the time to reach the world;
- events.txt: the window's CPU seconds (door, server A, server B) and the door's own delay.
A client's RakNet peer is the door when it goes through the door, so its rtt and loss are to the
door; the door's delay line covers the rest.

Prints `COMPARE | ...` lines, one block per run, then a table.
"""
import glob
import math
import os
import re
import sys


def pct(v, p):
    if not v:
        return float("nan")
    v = sorted(v)
    k = (len(v) - 1) * p / 100.0
    f = math.floor(k)
    c = min(f + 1, len(v) - 1)
    return v[f] + (v[c] - v[f]) * (k - f)


def read(path):
    try:
        return open(path, errors="replace").read()
    except OSError:
        return ""


def one_run(d):
    r = {"dir": d}
    lost = nakd = resends = late = dg_in = 0
    rtt_p50, rtt_p99, rtt_max, gaps, loops = [], [], [], [], []
    full_lines = 0
    for part, want in (("walk", None), ("pace", None)):
        txt = read(os.path.join(d, "client", part + ".txt"))
        most = max([int(m) for m in re.findall(r"\bin_world=(\d+)", txt)] or [0])
        for ln in txt.splitlines():
            m = re.search(r"in_world=(\d+).*max_loop_ms=(\d+).*period: lost_back=(\d+).*nakd_in=(\d+).*resends=(\d+) late_in=(\d+) numbered in=(\d+)", ln)
            if m and most and int(m.group(1)) == most:
                full_lines += 1
                loops.append(int(m.group(2)))
                lost += int(m.group(3)); nakd += int(m.group(4)); resends += int(m.group(5)); late += int(m.group(6)); dg_in += int(m.group(7))
                q = re.search(r"rtt_ms n=\d+ p50=(\d+)-(\d+) p99=(\d+)-(\d+) max=(\d+)-(\d+)", ln)
                if q:
                    rtt_p50.append(int(q.group(2))); rtt_p99.append(int(q.group(4))); rtt_max.append(int(q.group(6)))
            g = re.match(r"gap client=\d+ name=(\S+) .*longest_s2c_gap_ms=(\d+)", ln)
            if g:
                gaps.append(int(g.group(2)))
    msgs, byts, others, sent, decode, to_world, kicks, players = [], [], [], [], 0, [], 0, 0
    for f in glob.glob(os.path.join(d, "client", "*", "fake-*.log")):
        txt = read(f)
        if "refused: already connected" in txt and "Client connected to" not in txt:
            continue
        m = None
        for m in re.finditer(r"summary: name=(\S+) .*?in_world_ms=(\d+) msgs_in=(\d+) bytes_in=(\d+) updates_sent=(\d+).*?other_player_updates=(\d+) resends=(\d+) decode_errors=(\d+)", txt):
            pass
        if m is None:
            continue
        players += 1
        to_world.append(int(m.group(2))); msgs.append(int(m.group(3))); byts.append(int(m.group(4)))
        sent.append(int(m.group(5))); others.append(int(m.group(6))); decode += int(m.group(8))
        kicks += len(re.findall(r"(?i)kick|access denied", txt))
    ev = read(os.path.join(d, "events.txt"))
    cpu = re.search(r"window of (\d+) s with (\d+) players: CPU seconds used: door ([\d.]+), server A ([\d.]+), server B ([\d.]+)", ev)
    delay = re.search(r"door delay in the window: ok door delay \| up \(client datagram read to sent on\) (.*?) \| down, upper bound per pass (.*)", ev)
    rep = read(next(iter(glob.glob(os.path.join(d, "report-*.txt"))), ""))
    sw = re.search(r"crossings started (\d+): switched to the other server (\d+)", rep)
    gp = re.search(r"gap across the switch \(ms, (\d+) crossings\): min (\d+), p50 (\d+), p90 (\d+), p99 (\d+), max (\d+)", rep)
    r.update(players=players, lines=full_lines, lost=lost, nakd=nakd, resends=resends, late=late, dg_in=dg_in,
             rtt_p50=max(rtt_p50 or [0]), rtt_p99=pct(rtt_p99, 50), rtt_max=max(rtt_max or [0]), loop=max(loops or [0]),
             gaps=gaps, msgs=msgs, byts=byts, others=others, sent=sent, decode=decode, to_world=to_world, kicks=kicks,
             cpu=(int(cpu.group(1)), int(cpu.group(2)), float(cpu.group(3)), float(cpu.group(4)), float(cpu.group(5))) if cpu else None,
             delay=(delay.group(1), delay.group(2).strip()) if delay else None,
             crossings=(int(sw.group(1)), int(sw.group(2))) if sw else None,
             switch_gap=tuple(int(x) for x in gp.groups()) if gp else None)
    return r


def esc(s):
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def main():
    runs, svg, title = [], None, "the same players: straight to one server, and through the door"
    a = sys.argv[1:]
    i = 0
    while i < len(a):
        if a[i] == "--svg":
            svg = a[i + 1]; i += 2
        elif a[i] == "--title":
            title = a[i + 1]; i += 2
        else:
            label, d = a[i].split("=", 1)
            runs.append((label, one_run(d))); i += 1
    if not runs:
        print(__doc__)
        return 2
    for label, r in runs:
        n = max(r["players"], 1)
        print(f"COMPARE | {label}: {r['dir']}")
        print(f"COMPARE |   players {r['players']}; 10 s lines with all in the world {r['lines']}; kick lines {r['kicks']}; decode errors {r['decode']}")
        print(f"COMPARE |   RakNet to the client's peer: lost_back {r['lost']}, nakd_in {r['nakd']}, resends {r['resends']}, late_in {r['late']} of {r['dg_in']} numbered datagrams in; rtt p50 < {r['rtt_p50']} ms, p99 (median line) < {r['rtt_p99']:.0f} ms, worst < {r['rtt_max']} ms")
        if r["gaps"]:
            print(f"COMPARE |   longest silence from the server per player (ms, {len(r['gaps'])} players): p50 {pct(r['gaps'], 50):.0f}, p90 {pct(r['gaps'], 90):.0f}, max {max(r['gaps'])}")
        if r["msgs"]:
            print(f"COMPARE |   per player: messages in median {pct(r['msgs'], 50):.0f}, MB in median {pct(r['byts'], 50) / 1e6:.2f}, other players' updates median {pct(r['others'], 50):.0f}, own updates sent median {pct(r['sent'], 50):.0f}; time to reach the world (ms) median {pct(r['to_world'], 50):.0f}, max {max(r['to_world'])}")
        if r["cpu"]:
            w, pl, cd, ca, cb = r["cpu"]
            print(f"COMPARE |   CPU in the {w} s window, {pl} players: door {cd:.2f} s = {100 * cd / w:.1f}% of a core = {100 * cd / w / pl:.3f}% per player; server A {ca:.1f} s ({100 * ca / w:.0f}%), server B {cb:.1f} s ({100 * cb / w:.0f}%)")
        if r["delay"]:
            print(f"COMPARE |   the door's own delay: up {r['delay'][0]}; down (upper bound per pass) {r['delay'][1]}")
        if r["crossings"]:
            print(f"COMPARE |   crossings started {r['crossings'][0]}, switched {r['crossings'][1]}" + (f"; gap across the switch (ms) p50 {r['switch_gap'][2]}, p90 {r['switch_gap'][3]}, max {r['switch_gap'][5]}" if r["switch_gap"] else ""))
    if svg:
        draw(svg, title, runs)
    return 0


def draw(path, title, runs):
    W, H = 1500, 1500   # square: qlmanage's thumbnail crops a wide page
    cols = ["#888", "#27c", "#e83", "#1a6", "#a3c"]
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" font-family="Helvetica, Arial" font-size="13">',
         f'<rect width="{W}" height="{H}" fill="#fff"/>',
         f'<text x="20" y="30" font-size="19" font-weight="bold">{esc(title)}</text>']
    for k, (label, r) in enumerate(runs):
        o.append(f'<rect x="20" y="{46 + 22 * k}" width="14" height="14" fill="{cols[k % len(cols)]}"/><text x="42" y="{58 + 22 * k}" font-size="14">{esc(label)} ({r["players"]} players)</text>')

    def panel(x0, y0, w, h, name, series, unit, logy=False):
        # series: per run a sorted list of per-player values, drawn as a line of points by rank
        o.append(f'<text x="{x0}" y="{y0 - 8}" font-weight="bold">{esc(name)}</text>')
        o.append(f'<rect x="{x0}" y="{y0}" width="{w}" height="{h}" fill="#fafafa" stroke="#ccc"/>')
        allv = [v for s in series for v in s]
        if not allv:
            o.append(f'<text x="{x0 + 10}" y="{y0 + 24}" fill="#888">no data</text>')
            return
        top = max(allv) * 1.08 or 1.0
        f = (lambda v: math.log10(max(v, 1)) / math.log10(max(top, 10))) if logy else (lambda v: v / top)
        ticks = [t for t in (1, 10, 100, 1000, 10000, 100000) if t <= top] if logy else [top * j / 4 for j in range(5)]
        for t in ticks:
            y = y0 + h - f(t) * h
            o.append(f'<line x1="{x0}" y1="{y:.1f}" x2="{x0 + w}" y2="{y:.1f}" stroke="#e4e4e4"/><text x="{x0 - 6}" y="{y + 4:.1f}" text-anchor="end" font-size="11">{t:,.0f}</text>')
        for k, s in enumerate(series):
            s = sorted(s)
            if not s:
                continue
            pts = " ".join(f"{x0 + (i + 0.5) / len(s) * w:.1f},{y0 + h - f(v) * h:.1f}" for i, v in enumerate(s))
            o.append(f'<polyline points="{pts}" fill="none" stroke="{cols[k % len(cols)]}" stroke-width="1.6"/>')
            for i, v in enumerate(s):
                o.append(f'<circle cx="{x0 + (i + 0.5) / len(s) * w:.1f}" cy="{y0 + h - f(v) * h:.1f}" r="2.4" fill="{cols[k % len(cols)]}"/>')
        o.append(f'<text x="{x0 + w / 2}" y="{y0 + h + 18}" text-anchor="middle" font-size="11">each player, sorted low to high; {esc(unit)}</text>')

    top_y = 80 + 22 * len(runs) + 40
    panel(80, top_y, 620, 520, "longest silence from the server, per player", [r["gaps"] for _, r in runs], "ms, log scale", logy=True)
    panel(800, top_y, 620, 520, "messages received, per player", [r["msgs"] for _, r in runs], "messages in the whole run")
    panel(80, top_y + 620, 620, 520, "other players' updates received, per player", [r["others"] for _, r in runs], "updates in the whole run")
    # CPU bars and the loss counts as text
    x0, y0, w, h = 800, top_y + 620, 620, 520
    o.append(f'<text x="{x0}" y="{y0 - 8}" font-weight="bold">CPU in the window (% of one core): door, server A, server B; and what the clients lost</text>')
    o.append(f'<rect x="{x0}" y="{y0}" width="{w}" height="{h}" fill="#fafafa" stroke="#ccc"/>')
    rows = [(label, r) for label, r in runs if r["cpu"]]
    top = max([100 * max(r["cpu"][2], r["cpu"][3], r["cpu"][4]) / r["cpu"][0] for _, r in rows] or [1]) * 1.15
    bw = (w - 40) / max(len(runs) * 3 + len(runs), 1)
    for k, (label, r) in enumerate(runs):
        gx = x0 + 20 + k * bw * 4
        if r["cpu"]:
            for j, (nm, val) in enumerate((("door", r["cpu"][2]), ("A", r["cpu"][3]), ("B", r["cpu"][4]))):
                p = 100 * val / r["cpu"][0]
                bh = p / top * (h - 70)
                o.append(f'<rect x="{gx + j * bw:.1f}" y="{y0 + h - 50 - bh:.1f}" width="{bw - 4:.1f}" height="{bh:.1f}" fill="{cols[k % len(cols)]}" opacity="{1.0 if nm == "door" else 0.45}"/>')
                o.append(f'<text x="{gx + j * bw + (bw - 4) / 2:.1f}" y="{y0 + h - 54 - bh:.1f}" text-anchor="middle" font-size="11">{p:.1f}</text>')
                o.append(f'<text x="{gx + j * bw + (bw - 4) / 2:.1f}" y="{y0 + h - 36}" text-anchor="middle" font-size="11">{nm}</text>')
        o.append(f'<text x="{gx}" y="{y0 + h - 20}" font-size="11">lost {r["lost"]}, resent {r["resends"]}</text>')
        o.append(f'<text x="{gx}" y="{y0 + h - 6}" font-size="11">kicks {r["kicks"]}, bad {r["decode"]}</text>')
    o.append("</svg>")
    open(path, "w").write("\n".join(o))


if __name__ == "__main__":
    sys.exit(main())
