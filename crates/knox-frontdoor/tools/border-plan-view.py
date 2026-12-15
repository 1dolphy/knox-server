#!/usr/bin/env python3
"""The test border seen from above (BORDER.md): the line, the door's bands, the strip, the
keepers' loaded area and the load client's walkers on their circles. Standard library only.

    python3 -I border-plan-view.py OUT.svg [--clients N] [--radius R] [--line X] [--hyst H]

The walkers' directions come from the load client's own generator (knox-loadclient.rs: Rng,
xorshift64* seeded 0x6b6e6f7812345678; with --layout server each client draws its phase with
unit() and then its guid with next()). A circle walker starts at the spawn, which lies on its
circle; the circle's centre is the spawn minus radius x (cos a0, sin a0).
"""
import math
import sys

M64 = (1 << 64) - 1


class Rng:
    def __init__(self, s):
        self.s = s

    def next(self):
        s = self.s
        s ^= s >> 12
        s ^= (s << 25) & M64
        s ^= s >> 27
        self.s = s
        return (s * 0x2545F4914F6CDD1D) & M64

    def unit(self):
        return float(self.next() >> 40) / float(1 << 24)


def phases(n):
    r = Rng(0x6B6E6F7812345678)
    out = []
    for _ in range(n):
        out.append(r.unit() * math.tau)
        r.next()
    return out


def arg(name, default):
    a = sys.argv
    return type(default)(a[a.index(name) + 1]) if name in a else default


def walkers(n, radius, line, hyst, spawn=(7396.5, 6017.5)):
    """Per client: (index, phase, centre, east reach, west reach, crosses)."""
    ox, oy = spawn
    out = []
    for k, a0 in enumerate(phases(n)):
        cx, cy = ox - radius * math.cos(a0), oy - radius * math.sin(a0)
        east, west = cx + radius, cx - radius
        out.append((k + 1, a0, (cx, cy), east, west, east > line + hyst + 0.5 and west < line - hyst - 0.5))
    return out


def main():
    out = sys.argv[1]
    n = arg("--clients", 24)
    radius = arg("--radius", 24.0)
    line = arg("--line", 7400.0)
    hyst = arg("--hyst", 3.0)
    ws = walkers(n, radius, line, hyst)
    x0, x1, y0, y1 = 7300.0, 7500.0, 5935.0, 6100.0
    W, H = 1500, 1500
    pad = 70
    sc = min((W - 2 * pad) / (x1 - x0), (H - 330 - pad) / (y1 - y0))
    X = lambda x: pad + (x - x0) * sc
    Y = lambda y: 130 + (y - y0) * sc
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" font-family="Helvetica, Arial" font-size="13">',
         f'<rect width="{W}" height="{H}" fill="#fff"/>',
         '<text x="20" y="32" font-size="20" font-weight="bold">BORDER.md test border from above: the line x = 7400, the door\'s bands, the strip, the walkers</text>',
         f'<text x="20" y="56" fill="#444">Tiles. A west of the line, B east. Walkers: the load client\'s circle path, radius {radius:g}, through the spawn; directions from its own RNG (clients 1..{n}).</text>']
    # strip: 60 tiles each side
    o.append(f'<rect x="{X(line-60):.1f}" y="{Y(y0):.1f}" width="{X(line+60)-X(line-60):.1f}" height="{Y(y1)-Y(y0):.1f}" fill="#fff6d8"/>')
    o.append(f'<text x="{X(line-60)+4:.1f}" y="{Y(y0)+16:.1f}" fill="#a80">the strip: 60 tiles each side, what a client can hold at the switch (13 x 13 chunks of 8 tiles, + 1 chunk, + 3)</text>')
    # keepers' loaded area: 13x13 chunks round the spawn's chunk
    sx_, sy_ = 7396.5, 6017.5
    ccx, ccy = math.floor(sx_ / 8), math.floor(sy_ / 8)
    kx0, ky0 = (ccx - 6) * 8, (ccy - 6) * 8
    o.append(f'<rect x="{X(kx0):.1f}" y="{Y(ky0):.1f}" width="{104*sc:.1f}" height="{104*sc:.1f}" fill="none" stroke="#2a7" stroke-width="2" stroke-dasharray="8 5"/>')
    o.append(f'<text x="{X(kx0)+4:.1f}" y="{Y(ky0+104)-6:.1f}" fill="#2a7">keepers\' loaded area (13 x 13 chunks round the spawn), on A and on B</text>')
    # bands
    for xb, col, lab, dy in [(line - 10, "#999", "cancel X-10", 0), (line - 6, "#06c", "prepare X-6", 16), (line + 3, "#c0c", "switch X+3", 32), (line - 3, "#c0c", "B->A switch X-3", 48)]:
        o.append(f'<line x1="{X(xb):.1f}" y1="{Y(y0):.1f}" x2="{X(xb):.1f}" y2="{Y(y1):.1f}" stroke="{col}" stroke-width="1.2" stroke-dasharray="4 4"/>')
        o.append(f'<text x="{X(xb)+3:.1f}" y="{Y(y1)+18+dy:.1f}" fill="{col}" font-size="12">{lab}</text>')
    o.append(f'<line x1="{X(line):.1f}" y1="{Y(y0):.1f}" x2="{X(line):.1f}" y2="{Y(y1):.1f}" stroke="#d00" stroke-width="3"/>')
    o.append(f'<text x="{X(line)+5:.1f}" y="{Y(y0)+36:.1f}" fill="#d00" font-weight="bold">the line x = 7400</text>')
    o.append(f'<text x="{X(line-45):.1f}" y="{Y(y0)+60:.1f}" font-size="18" font-weight="bold" fill="#555">A</text>')
    o.append(f'<text x="{X(line+40):.1f}" y="{Y(y0)+60:.1f}" font-size="18" font-weight="bold" fill="#555">B</text>')
    # walkers
    nc = 0
    for k, a0, (cx, cy), east, west, crosses in ws:
        col = "#1a6" if crosses else "#bbb"
        nc += crosses
        o.append(f'<circle cx="{X(cx):.1f}" cy="{Y(cy):.1f}" r="{radius*sc:.1f}" fill="none" stroke="{col}" stroke-width="{1.4 if crosses else 0.8}" opacity="0.8"/>')
        lx, ly = cx + (radius + 2) * math.cos(a0 + math.pi), cy + (radius + 2) * math.sin(a0 + math.pi)
    o.append(f'<circle cx="{X(sx_):.1f}" cy="{Y(sy_):.1f}" r="6" fill="#000"/>')
    o.append(f'<text x="{X(sx_)-8:.1f}" y="{Y(sy_)-10:.1f}" text-anchor="end" font-weight="bold">spawn (7396.5, 6017.5)</text>')
    ty = Y(y1) + 90
    o.append(f'<text x="20" y="{ty:.0f}" font-size="15">{nc} of {n} circles reach past both switch lines (green); grey ones never cross. A lap of {2*math.pi*radius:.0f} tiles at 8 tiles/s takes {2*math.pi*radius/8:.0f} s: two crossings a lap.</text>')
    crossers = [k for k, *_r, c in ws if c]
    o.append(f'<text x="20" y="{ty+22:.0f}" font-size="13" fill="#444">crossing walkers: {", ".join(map(str, crossers))}</text>')
    o.append('</svg>')
    open(out, "w").write("\n".join(o))
    print(f"crossers {nc}/{n}: {crossers}")
    print("phases deg:", " ".join(f"{k}:{math.degrees(a0):.0f}" for k, a0, *_ in ws))


if __name__ == "__main__":
    main()
