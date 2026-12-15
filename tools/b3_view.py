#!/usr/bin/env python3
"""B3 series view: one picture of a series of mmo_probe runs (tick time and the exact-cut checks).

    python3 tools/b3_view.py OUT.svg LABEL=RUN_DIR [LABEL=RUN_DIR ...]

Each RUN_DIR is a sandbox/probe/town-* folder with knox_ferric.results. Draws:
  - left: tick update median and p99 (bars), period p99 (tick), ticks late over 110 ms (number),
    against the board's fit for stock-shaped Knox (median 9.8 ms + 0.111 ms a player);
  - right: the checks each run must pass, red when a run that must show 0 does not (verify runs) or a
    control that must show > 0 shows 0.
Writes OUT.svg and, through qlmanage, OUT.png beside it.
"""
import os
import subprocess
import sys
import tempfile


def read(path):
    kv = {}
    with open(path) as f:
        for line in f:
            if "=" in line:
                k, v = line.rstrip("\n").split("=", 1)
                kv[k] = v
    return kv


def num(kv, k, default=None):
    v = kv.get(k)
    if v is None:
        return default
    try:
        return float(v)
    except ValueError:
        return default


# (key, rule, label): rule "zero" means it must be 0 when the run verifies; "pos" must be > 0;
# "ctl" must be > 0 in a control run.
CHECKS = [
    ("animal_verify_players_violations", "zero", "animal players: violations"),
    ("animal_verify_players_kept_near", "pos", "animal players: kept near"),
    ("animal_verify_violations", "zero", "animal zombies: violations"),
    ("net_zombie_index_verify_differed", "zero", "0l net zombie index: differed"),
    ("net_zombie_index_verify_checked", "pos", "0l: answers checked"),
    ("los_index_verify_differed", "zero", "0m LOS index: differed"),
    ("los_index_verify_checked", "pos", "0m: answers checked"),
    ("chunk_saves_total", "info", "chunk downloads measured"),
    ("chunk_same_as_last", "info", "  of them same bytes as last"),
]


def esc(s):
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(2)
    out = sys.argv[1]
    runs = []
    for a in sys.argv[2:]:
        label, d = a.split("=", 1)
        p = os.path.join(d, "knox_ferric.results")
        kv = read(p) if os.path.exists(p) else {}
        runs.append((label, d, kv))

    W, H = 1700, 120 + 70 * max(len(runs), 5) + 60
    s = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" font-family="Helvetica" font-size="13">',
         f'<rect width="{W}" height="{H}" fill="#fbfbf8"/>',
         '<text x="20" y="30" font-size="18" font-weight="bold">B3 series: tick time per run and the exact-cut checks</text>',
         '<text x="20" y="50" fill="#555">bars: update median (dark) and p99 (light); black tick: period p99; dashed: the board fit 9.8 ms + 0.111 ms a player (median); red line: 100 ms (10 Hz)</text>']
    # Left panel: tick time.
    x0, x1, top = 220, 820, 90
    ms_max = 200.0
    sx = lambda ms: x0 + (x1 - x0) * min(ms, ms_max) / ms_max
    for ms in range(0, int(ms_max) + 1, 25):
        s.append(f'<line x1="{sx(ms):.1f}" y1="{top - 10}" x2="{sx(ms):.1f}" y2="{top + 70 * len(runs)}" stroke="#e3e3e3"/>')
        s.append(f'<text x="{sx(ms):.1f}" y="{top - 14}" text-anchor="middle" fill="#777">{ms}</text>')
    s.append(f'<line x1="{sx(100):.1f}" y1="{top - 10}" x2="{sx(100):.1f}" y2="{top + 70 * len(runs)}" stroke="#c33" stroke-width="1.5"/>')
    for i, (label, d, kv) in enumerate(runs):
        y = top + 70 * i
        s.append(f'<text x="20" y="{y + 20}" font-weight="bold">{esc(label)}</text>')
        players = num(kv, "server_players_measured_max")
        s.append(f'<text x="20" y="{y + 38}" fill="#555">{esc(os.path.basename(d))[:30]}</text>')
        if not kv:
            s.append(f'<text x="{x0}" y="{y + 25}" fill="#c33">no results (NOT RUN or failed)</text>')
            continue
        med = num(kv, "server_update_median_us", 0) / 1000
        p99 = num(kv, "server_update_p99_us", 0) / 1000
        per99 = num(kv, "server_period_p99_us", 0) / 1000
        late = num(kv, "server_ticks_late_over_110ms", 0)
        measured = num(kv, "server_ticks_measured", 0)
        s.append(f'<rect x="{x0}" y="{y + 6}" width="{sx(p99) - x0:.1f}" height="26" fill="#9cc3e6"/>')
        s.append(f'<rect x="{x0}" y="{y + 6}" width="{sx(med) - x0:.1f}" height="26" fill="#2b6cb0"/>')
        s.append(f'<line x1="{sx(per99):.1f}" y1="{y + 2}" x2="{sx(per99):.1f}" y2="{y + 36}" stroke="#000" stroke-width="2"/>')
        if players:
            fit = 9.8 + 0.111 * players
            s.append(f'<line x1="{sx(fit):.1f}" y1="{y}" x2="{sx(fit):.1f}" y2="{y + 38}" stroke="#2b6cb0" stroke-dasharray="4,3" stroke-width="2"/>')
        s.append(f'<text x="{x0}" y="{y + 52}" fill="#333">median {med:.1f} ms, p99 {p99:.1f} ms, period p99 {per99:.1f} ms; '
                 f'{int(late)} of {int(measured)} ticks late; players {int(players or 0)}</text>')
    # Right panel: checks.
    cx = 880
    s.append(f'<text x="{cx}" y="{top - 14}" font-weight="bold">checks (red: a rule broken; grey: not measured in this run)</text>')
    colw = (W - (cx + 230) - 20) / max(len(runs), 1)
    for j, (label, _, _) in enumerate(runs):
        s.append(f'<text x="{cx + 230 + colw * j + colw / 2:.0f}" y="{top + 4}" text-anchor="middle" font-size="11">{esc(label)[:14]}</text>')
    for r, (key, rule, text) in enumerate(CHECKS):
        y = top + 24 + 26 * r
        s.append(f'<text x="{cx}" y="{y + 14}">{esc(text)}</text>')
        for j, (label, _, kv) in enumerate(runs):
            v = num(kv, key)
            ctl = "ctl" in label
            verifying = num(kv, "animal_verify_players_checked", 0) > 0 or num(kv, "los_index_verify_checked", 0) > 0 or num(kv, "net_zombie_index_verify_checked", 0) > 0
            colour, shown = "#ddd", "-"
            if v is not None:
                shown = f"{int(v)}"
                colour = "#e8f3e8"
                if rule == "zero" and verifying:
                    bad = (v > 0) if not ctl else (key == "animal_verify_players_violations" and v == 0)
                    colour = "#f4b6b6" if bad else "#bfe3bf"
                elif rule == "pos" and verifying:
                    colour = "#f4b6b6" if v <= 0 else "#bfe3bf"
                elif rule == "info":
                    colour = "#eef"
            x = cx + 230 + colw * j
            s.append(f'<rect x="{x + 4:.0f}" y="{y}" width="{colw - 8:.0f}" height="20" fill="{colour}"/>')
            s.append(f'<text x="{x + colw / 2:.0f}" y="{y + 14}" text-anchor="middle" font-size="12">{shown}</text>')
    s.append(f'<text x="20" y="{H - 20}" fill="#777">control runs (label with "ctl"): animal player violations must be &gt; 0 (red if 0)</text>')
    s.append("</svg>")
    with open(out, "w") as f:
        f.write("\n".join(s))
    png_dir = tempfile.mkdtemp()
    subprocess.run(["qlmanage", "-t", "-s", str(W), "-o", png_dir, out], capture_output=True)
    made = os.path.join(png_dir, os.path.basename(out) + ".png")
    if os.path.exists(made):
        png = out[:-4] + ".png"
        os.replace(made, png)
        # qlmanage draws a W-wide square with the picture centred: crop to the picture.
        subprocess.run(["sips", "-c", str(H), str(W), png], capture_output=True)
        print(out[:-4] + ".png")
    print(out)


if __name__ == "__main__":
    main()
