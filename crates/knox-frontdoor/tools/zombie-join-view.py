#!/usr/bin/env python3
"""Both zombie joins on the switch's clock: the conductor's frames (zombie at the door seen /
gone), the door's events, and the zombie messages each way. Usage: zjoin-view.py OUT.svg"""
import os
import sys
L = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "sandbox", "layers", "")
JOINS = [
    dict(name="join 1, forget OFF (control)", d="keep-cross-real-z1-forget-off-20261129T184231Z",
         sw_wall="18:41:02.05Z", view0=(18, 40, 3), sw_s=18 * 3600 + 41 * 60 + 2.05,
         seen_band=(50, 63), seen=[57, 61, 63], gone_band=(65, 82), gone=[65, 72]),
    dict(name="join 2, forget ON", d="keep-cross-real-z2-forget-on-20261129T184625Z",
         sw_wall="18:44:54.32Z", view0=(18, 43, 55), sw_s=18 * 3600 + 44 * 60 + 54.32,
         seen_band=None, seen=[57, 59], gone_band=(60, 64), gone=[60, 64]),
]
# The conductor's frame list for join 1 says "the zombie is at the door at +50 s through +63 s"
# and "GONE at +65 s and in every frame after, to +82 s"; for join 2 "+57 s and +59 s at the
# door; GONE at +60 s and in every frame after". Bands are the ranges they stated; squares are
# the frames they named or kept.

def load(j):
    rows = []
    for line in open(L + j["d"] + "/trace.tsv"):
        f = line.rstrip("\n").split("\t")
        if len(f) < 6:
            continue
        rows.append((int(f[0]), f[1], f[3], int(f[4]), int(f[5]), f[6] if len(f) > 6 else ""))
    sw = next(r[0] for r in rows if r[1] == "switch")
    j["sw"] = sw
    rel = lambda t: (t - sw) / 1e6
    ev = dict(cmd=[], forget=[], zl_a=[], zl_b=[], zs_b=[], up46=[], up56=[], up163=[], drop=[])
    for t, k, be, mid, n, note in rows:
        x = rel(t)
        if k == "cmd":
            ev["cmd"].append((x, note))
        elif k == "forget":
            ev["forget"].append(x)
        elif k == "up-drop":
            ev["drop"].append((x, note))
        elif k == "down" and mid == 45:
            (ev["zl_a"] if be == "0" else ev["zl_b"]).append((x, note.split("zlist ")[1].split(":")[0] if "zlist" in note else "?"))
        elif k == "down" and mid in (48, 49) and be == "1" and n > 6:
            ev["zs_b"].append(x)
        elif k == "up" and mid == 46:
            ev["up46"].append(x)
        elif k == "up" and mid == 56:
            ev["up56"].append(x)
        elif k == "up" and mid == 163:
            ev["up163"].append(x)
    j["ev"] = ev
    h, m, s = j["view0"]
    v0 = h * 3600 + m * 60 + s
    r = lambda o: v0 + o - j["sw_s"]
    j["frames"] = [(r(o), True) for o in j["seen"]] + [(r(o), False) for o in j["gone"]]
    j["bands"] = ([(r(j["seen_band"][0]), r(j["seen_band"][1]), True)] if j["seen_band"] else []) + [(r(a), r(b), False) for a, b in [j["gone_band"]]]


for j in JOINS:
    load(j)

W, H = 1700, 1700
X0, X1 = 150, 1640
T0, T1 = -12.0, 40.0
sx = lambda t: X0 + (t - T0) / (T1 - T0) * (X1 - X0)
o = []
o.append(f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" font-family="Helvetica, Arial" font-size="13">')
o.append(f'<rect width="{W}" height="{H}" fill="#ffffff"/>')
o.append('<text x="20" y="30" font-size="20" font-weight="bold">Real-client zombie joins: the zombie at the door, on the switch\'s clock</text>')
o.append('<text x="20" y="52" fill="#444">Frames: the conductor\'s 2 s captures (green = the zombie at the kitchen door seen, grey = gone). Door: knox-frontdoor trace. Seconds from the door\'s switch to B.</text>')

# axis
ay = 90
o.append(f'<line x1="{X0}" y1="{ay}" x2="{X1}" y2="{ay}" stroke="#000"/>')
t = int(T0)
while t <= T1:
    x = sx(t)
    o.append(f'<line x1="{x:.1f}" y1="{ay-4}" x2="{x:.1f}" y2="{ay+4}" stroke="#000"/>')
    if t % 2 == 0:
        o.append(f'<text x="{x:.1f}" y="{ay-8}" text-anchor="middle" font-size="11">{t:+d} s</text>')
    t += 1

lane_h = 420
for k, j in enumerate(JOINS):
    y0 = 110 + k * lane_h
    ev = j["ev"]
    o.append(f'<rect x="10" y="{y0}" width="{W-20}" height="{lane_h-20}" fill="{"#fbfbfb" if k==0 else "#f6fbff"}" stroke="#ccc"/>')
    o.append(f'<text x="20" y="{y0+22}" font-size="16" font-weight="bold">{j["name"]}: switch {j["sw_wall"]}</text>')
    # switch line
    xs = sx(0)
    o.append(f'<line x1="{xs:.1f}" y1="{y0+30}" x2="{xs:.1f}" y2="{y0+lane_h-30}" stroke="#d00" stroke-width="2"/>')
    o.append(f'<text x="{xs+4:.1f}" y="{y0+42}" fill="#d00" font-size="12">switch to B</text>')
    # 5 s rule window
    o.append(f'<rect x="{sx(0):.1f}" y="{y0+52}" width="{sx(5)-sx(0):.1f}" height="14" fill="#ffd9a8"/>')
    o.append(f'<text x="{sx(5)+4:.1f}" y="{y0+63}" font-size="11" fill="#a60">the client drops a zombie 5 s after its last update (IsoZombie, lastRemoteUpdate &gt; 5000)</text>')
    # frames row
    fy = y0 + 95
    o.append(f'<text x="20" y="{fy+5}" font-weight="bold">frames</text>')
    for a, b, seen in j["bands"]:
        o.append(f'<rect x="{sx(a):.1f}" y="{fy-4}" width="{sx(b)-sx(a):.1f}" height="8" fill="{"#9d9" if seen else "#ddd"}"/>')
    if not j["seen_band"]:
        pass
    else:
        pass
    if k == 1:
        o.append(f'<text x="{sx(j["bands"][-1][1])+8:.1f}" y="{fy+4}" font-size="11" fill="#777">... and every frame after</text>')
    for t, seen in j["frames"]:
        if T0 <= t <= T1:
            o.append(f'<rect x="{sx(t)-6:.1f}" y="{fy-10}" width="12" height="20" fill="{"#2a2" if seen else "#bbb"}" stroke="#555" stroke-width="0.5"/>')
    seen = [t for t, s in j["frames"] if s]
    gone = [t for t, s in j["frames"] if not s]
    ls, fg = max(seen), min(gone)
    o.append(f'<text x="{sx(fg)+10:.1f}" y="{fy+28}" font-size="12">last seen {ls:+.1f} s, gone {fg:+.1f} s</text>')
    # door row
    dy = y0 + 150
    o.append(f'<text x="20" y="{dy+5}" font-weight="bold">door</text>')
    for x, note in ev["cmd"]:
        if T0 <= x <= T1 and note in ("prepare", "detach", "go"):
            o.append(f'<line x1="{sx(x):.1f}" y1="{dy-8}" x2="{sx(x):.1f}" y2="{dy+8}" stroke="#06c" stroke-width="2"/>')
    o.append(f'<text x="{sx(-0.47)-6:.1f}" y="{dy-12}" font-size="11" text-anchor="end" fill="#06c">prepare / detach / go (within 0.5 s)</text>')
    if ev["forget"]:
        o.append(f'<rect x="{sx(0)-5:.1f}" y="{dy-9}" width="10" height="18" fill="#c0c"/>')
        o.append(f'<text x="{sx(0)+8:.1f}" y="{dy+5}" font-size="12" fill="#c0c">8 ZombieDeleteOnClient (ids 0-32767), {(ev["forget"][-1]-ev["forget"][0])*1e6:.0f} µs, ending {-ev["forget"][-1]*1e6:.0f} µs before the switch</text>')
    else:
        o.append(f'<text x="{sx(0)+8:.1f}" y="{dy+5}" font-size="12" fill="#888">no forget (control)</text>')
    # from A / from B row
    zy = y0 + 200
    o.append(f'<text x="20" y="{zy+5}" font-weight="bold">to the client</text>')
    for x, n in ev["zl_a"]:
        if T0 <= x <= 0:
            o.append(f'<circle cx="{sx(x):.1f}" cy="{zy}" r="5" fill="#f80"/>')
    za = [x for x, n in ev["zl_a"] if x < 0]
    o.append(f'<text x="{sx(T0)+4:.1f}" y="{zy-10}" font-size="11" fill="#f80">A: ZombieList, the 24 ids the client owns, every ~3 s (A\'s last zombie sync to the client: 59 s before the switch)</text>')
    early = [(x, n) for x, n in ev["zl_b"] if 0 <= x < 1.5]
    for x, n in ev["zl_b"]:
        if 0 <= x <= T1:
            o.append(f'<circle cx="{sx(x):.1f}" cy="{zy}" r="5" fill="#080"/>')

    j["early"] = early
    zb = [x for x in ev["zs_b"] if 0 <= x <= T1]
    for x in zb:
        o.append(f'<line x1="{sx(x):.1f}" y1="{zy-5}" x2="{sx(x):.1f}" y2="{zy+5}" stroke="#080" stroke-width="1"/>')
    first_b = min(zb) if zb else None
    seq = ", ".join(f"{n} (+{x*1000:.0f} ms)" for x, n in early)
    o.append(f'<text x="{sx(0)+8:.1f}" y="{zy+22}" font-size="11" fill="#080">B: ZombieList, ids the client now owns: {seq}; then {ev["zl_b"][-1][1]} every ~3 s</text>')
    o.append(f'<text x="{sx(0)+8:.1f}" y="{zy+37}" font-size="11" fill="#080">B\'s first zombie sync +{first_b*1000:.0f} ms, its copies at the horde point (7411,6017), 15 tiles east of the player</text>')
    # up row
    uy = y0 + 285
    o.append(f'<text x="20" y="{uy+5}" font-weight="bold">from the client</text>')
    for x in ev["up46"]:
        if T0 <= x <= T1:
            o.append(f'<rect x="{sx(x)-2:.1f}" y="{uy-6}" width="4" height="12" fill="#888"/>')
    for x in ev["up163"]:
        if T0 <= x <= T1:
            o.append(f'<rect x="{sx(x)-2:.1f}" y="{uy+12}" width="4" height="12" fill="#a33"/>')
    for x in ev["up56"]:
        if T0 <= x <= T1:
            o.append(f'<polygon points="{sx(x):.1f},{uy+30} {sx(x)-6:.1f},{uy+42} {sx(x)+6:.1f},{uy+42}" fill="#000"/>')
    for x, note in ev["drop"]:
        o.append(f'<text x="{sx(T0)+4:.1f}" y="{uy+78}" font-size="11">dropped: VehicleRequest at {x*1000:.0f} ms (no server)</text>')
    o.append(f'<text x="{sx(T0)+4:.1f}" y="{uy-14}" font-size="11" fill="#555">grey: ZombieSimulation(46), the zombies the client owns · red: ZombieHitThumpable(163) · black triangle: Thump(56)</text>')
    if k == 1:
        o.append(f'<text x="{sx(0.032)+8:.1f}" y="{uy+42}" font-size="11">Thump for A\'s zombie 24127 (Door) at +32 ms: B logged it "not consistent" and dropped it</text>')
    pre = [x for x in ev["up163"] if -12 < x < 0]
    if pre:
        o.append(f'<text x="{sx(T0)+4:.1f}" y="{uy+60}" font-size="11" fill="#a33">red before the switch: zombies the client owned hitting something, the door by the frames ({len(pre)} in the last 12 s; the last {-max(pre):.1f} s before the switch)</text>')
    hit = [x for x in ev["up163"] if x > 0]
    if hit:
        h0 = min(hit)
        o.append(f'<text x="{sx(h0):.1f}" y="{uy+60}" font-size="11" fill="#a33" text-anchor="{"end" if h0 > 25 else "start"}">B\'s copies, owned by the client, hitting something from {h0:+.1f} s</text>')

ny = 110 + 2 * lane_h + 10
o.append(f'<text x="20" y="{ny}" font-size="13">Join 1: the client kept A\'s zombie for 4-6 s after the switch, the 5 s rule. Join 2: the door deleted every id at the switch, and the zombie was gone in the next frame (+0.7 s).</text>')
o.append(f'<text x="20" y="{ny+20}" font-size="13">In both joins B\'s copy of that zombie was back at the horde point, 15 tiles east, out of view: a zombie\'s position lives on one server only (for the border design).</text>')
o.append('</svg>')
open(sys.argv[1], "w").write("\n".join(o))
print("ok", [(j["name"], max(t for t, s in j["frames"] if s), min(t for t, s in j["frames"] if not s)) for j in JOINS])
