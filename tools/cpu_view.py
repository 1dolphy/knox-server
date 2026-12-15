#!/usr/bin/env python3
"""Draws a layers.sh run's per-process CPU (its ps.txt, one sample every 15 s) as an SVG.

    python3 tools/cpu_view.py ps.txt OUT.svg "TITLE" CORES [P_CORES] [WINDOW_FROM_S WINDOW_TO_S]

One line per process (server1, server2, ..., door, client) and their total, in % of one core;
dashed lines at the machine's cores (CORES x 100 %) and its performance cores (P_CORES x 100 %).
The measured window, when given, is shaded.
"""
import re
import sys


def main():
    src, out, title, cores = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    pcores = int(sys.argv[5]) if len(sys.argv) > 5 else 0
    window = (float(sys.argv[6]), float(sys.argv[7])) if len(sys.argv) > 7 else None
    series = {}
    for line in open(src):
        m = re.match(r"t=(\d+)s (\S+) cpu=([\d.]+)", line)
        if m:
            series.setdefault(m.group(2), []).append((int(m.group(1)), float(m.group(3))))
    names = [n for n in series if n != "total"]
    times = sorted({t for v in series.values() for t, _ in v})
    total = [(t, sum(dict(series[n]).get(t, 0.0) for n in names)) for t in times]
    W, H, L, R, T, B = 1400, 700, 90, 220, 110, 70
    tmax = max(times) or 1
    ymax = max(cores * 100, max(c for _, c in total)) * 1.05

    def x(t):
        return L + (W - L - R) * t / tmax

    def y(c):
        return T + (H - T - B) * (1 - c / ymax)

    colors = ["#1f6fd1", "#e8692e", "#2a9d5b", "#8a5cc2", "#c23b5a", "#6b7a8f"]
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" font-family="Helvetica, Arial" font-size="14">',
         f'<rect width="{W}" height="{H}" fill="#fcfcfa"/>',
         f'<text x="{L}" y="40" font-size="24" font-weight="bold">{title}</text>',
         f'<text x="{L}" y="66" fill="#444">CPU of each process, % of one core, a sample every 15 s; the total is the sum of the processes.</text>']
    if window:
        o.append(f'<rect x="{x(window[0]):.1f}" y="{T}" width="{x(window[1]) - x(window[0]):.1f}" height="{H - T - B}" fill="#f3d9d0" opacity="0.6"/>')
        o.append(f'<text x="{x(window[0]) + 4:.1f}" y="{T + 16}" fill="#9a3b1c">measured ticks</text>')
    for c in range(0, int(ymax) + 1, 200):
        o.append(f'<line x1="{L}" x2="{W - R}" y1="{y(c):.1f}" y2="{y(c):.1f}" stroke="#e6e6e6"/>')
        o.append(f'<text x="{L - 8}" y="{y(c) + 5:.1f}" text-anchor="end" fill="#777">{c}%</text>')
    for t in range(0, tmax + 1, 60):
        o.append(f'<text x="{x(t):.1f}" y="{H - B + 22}" text-anchor="middle" fill="#777">{t} s</text>')
    for lim, label in [(cores * 100, f"all {cores} cores"), (pcores * 100, f"{pcores} performance cores")]:
        if lim:
            o.append(f'<line x1="{L}" x2="{W - R}" y1="{y(lim):.1f}" y2="{y(lim):.1f}" stroke="#c0392b" stroke-dasharray="6 5"/>')
            o.append(f'<text x="{W - R + 6}" y="{y(lim) + 5:.1f}" fill="#c0392b">{label}</text>')
    rows = [("total", total, "#111", 3)] + [(n, series[n], colors[i % len(colors)], 2) for i, n in enumerate(names)]
    for name, pts, col, width in rows:
        path = " ".join(f"{'M' if i == 0 else 'L'}{x(t):.1f},{y(c):.1f}" for i, (t, c) in enumerate(pts))
        o.append(f'<path d="{path}" fill="none" stroke="{col}" stroke-width="{width}"/>')
        t, c = pts[-1]
        o.append(f'<text x="{W - R + 6}" y="{y(c) + 5:.1f}" fill="{col}">{name} {c:.0f}%</text>')
    mean_total = sum(c for _, c in total) / len(total)
    o.append(f'<text x="{L}" y="{H - 20}" fill="#444">Mean total {mean_total:.0f}% of {cores * 100}% '
             f'({mean_total / cores:.0f}% of the machine). Peak total {max(c for _, c in total):.0f}%.</text>')
    o.append("</svg>")
    open(out, "w").write("\n".join(o))
    print(f"wrote {out}: {len(times)} samples, mean total {mean_total:.0f}%, peak {max(c for _, c in total):.0f}%")


if __name__ == "__main__":
    main()
