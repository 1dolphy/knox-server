#!/usr/bin/env python3
"""Joint voice run view: where the talker and listeners stood, and what each listener received in
each join, by the listener's own count (load client voice_rx lines) and by the server's rule
(knox_voice results voice_pair lines are not needed: the judge's verdict lines are read instead).

    python3 tools/joint_view.py OUT.svg RUN_DIR

RUN_DIR holds J<n>-listeners.txt and J<n>-judge-by-knox-server.txt for n = 1, 2, 3.
Writes OUT.svg and OUT.png (qlmanage, cropped).
"""
import os
import re
import subprocess
import sys
import tempfile

NAMES = {0: "La", 4: "Lb", 8: "Lc", 12: "Ld"}
JOINS = [(1, "J1 Knox, walls"), (2, "J2 stock (control)"), (3, "J3 Knox, walls, tables")]


def players(path):
    pos, rx = {}, {}
    if not os.path.exists(path):
        return pos, rx
    for line in open(path):
        if line.startswith("voice_player"):
            f = dict(kv.split("=", 1) for kv in line.split()[1:] if "=" in kv)
            pos[int(f["online_id"])] = (float(f["x"]), float(f["y"]))
        elif line.startswith("voice_rx"):
            f = dict(kv.split("=", 1) for kv in line.split()[1:] if "=" in kv)
            rx[int(f["listener"])] = int(f["packets"])
    return pos, rx


def verdict(path):
    out, pairs, ok = {}, {}, None
    if not os.path.exists(path):
        return out, ok
    for line in open(path):
        m = re.match(r"\s+T to (L[a-d]): .*\| stock (\d+)/(\d+) ticks, Knox (\d+)/\d+ \| ([^|]+)\|.*\| (\w+)\s*$", line)
        if m:
            pairs[m.group(1)] = (int(m.group(2)), int(m.group(3)), int(m.group(4)), m.group(5).strip(), m.group(6))
        if line.startswith("JOINT RUN OK"):
            ok = True
        elif line.startswith("JOINT RUN") and "FAIL" in line:
            ok = False
    return pairs, ok


def main():
    out, run = sys.argv[1], sys.argv[2]
    W, H = 1500, 760
    s = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" font-family="Helvetica" font-size="14">',
         f'<rect width="{W}" height="{H}" fill="#fbfbf8"/>',
         '<text x="20" y="32" font-size="20" font-weight="bold">Joint voice run 1: a real client talks; four listeners count what reaches them</text>',
         '<text x="20" y="54" fill="#555">left: where everyone stood (tiles); circles: Knox normal-speech reach 86 tiles (solid), stock 100 (dashed). right: packets each listener received of the 3,000 sent, per join.</text>']
    pos, _ = players(os.path.join(run, "J1-listeners.txt"))
    pos[16] = (10721.5, 10630.5)  # T: the conductor's client (from knox_voice results voice_pos id=16)
    # Map: x 10690..10870, y 10560..10700 -> panel.
    px0, py0, pw, ph = 40, 90, 700, 560
    xs, ys = (10690, 10870), (10560, 10700)
    sc = min(pw / (xs[1] - xs[0]), ph / (ys[1] - ys[0]))
    mx = lambda x: px0 + (x - xs[0]) * sc
    my = lambda y: py0 + (y - ys[0]) * sc
    s.append(f'<rect x="{px0}" y="{py0}" width="{(xs[1]-xs[0])*sc:.0f}" height="{(ys[1]-ys[0])*sc:.0f}" fill="#fff" stroke="#ccc"/>')
    tx, ty = pos[16]
    s.append(f'<clipPath id="map"><rect x="{px0}" y="{py0}" width="{(xs[1]-xs[0])*sc:.0f}" height="{(ys[1]-ys[0])*sc:.0f}"/></clipPath>')
    s.append(f'<circle clip-path="url(#map)" cx="{mx(tx):.1f}" cy="{my(ty):.1f}" r="{86*sc:.1f}" fill="none" stroke="#2b6cb0" stroke-width="2"/>')
    s.append(f'<circle clip-path="url(#map)" cx="{mx(tx):.1f}" cy="{my(ty):.1f}" r="{100*sc:.1f}" fill="none" stroke="#999" stroke-dasharray="6,4" stroke-width="2"/>')
    for pid, (x, y) in sorted(pos.items()):
        name = "T" if pid == 16 else NAMES.get(pid, str(pid))
        colour = "#c33" if name == "T" else "#222"
        s.append(f'<circle cx="{mx(x):.1f}" cy="{my(y):.1f}" r="6" fill="{colour}"/>')
        dx = 10 if name not in ("La",) else -30
        dy = -10 if name != "Lb" else -14
        s.append(f'<text x="{mx(x)+dx:.1f}" y="{my(y)+dy:.1f}" font-weight="bold" fill="{colour}">{name}</text>')
        if name != "T":
            d = ((x - tx) ** 2 + (y - ty) ** 2) ** 0.5
            s.append(f'<text x="{mx(x)+dx:.1f}" y="{my(y)+dy+30:.1f}" font-size="12" fill="#555">{d:.1f} tiles</text>')
    # Inset: 7 tiles round T, where La and Lb stand (too close to tell apart above).
    ix, iy, iw = px0 + 20, py0 + 330, 210
    s.append(f'<rect x="{ix}" y="{iy}" width="{iw}" height="{iw}" fill="#fff" stroke="#666"/>')
    s.append(f'<text x="{ix}" y="{iy - 6}" font-size="12" fill="#555">zoom: 14 x 14 tiles round T</text>')
    isc = iw / 14
    ixm = lambda x: ix + (x - (tx - 7)) * isc
    iym = lambda y: iy + (y - (ty - 7)) * isc
    for pid, (x, y) in sorted(pos.items()):
        if abs(x - tx) > 7 or abs(y - ty) > 7:
            continue
        name = "T" if pid == 16 else NAMES.get(pid, str(pid))
        colour = "#c33" if name == "T" else "#222"
        s.append(f'<circle cx="{ixm(x):.1f}" cy="{iym(y):.1f}" r="6" fill="{colour}"/>')
        s.append(f'<text x="{ixm(x) + 9:.1f}" y="{iym(y) + 5:.1f}" font-weight="bold" fill="{colour}">{name}</text>')
    lb = pos.get(4)
    if lb:
        s.append(f'<line x1="{ixm(tx):.1f}" y1="{iym(ty):.1f}" x2="{ixm(lb[0]):.1f}" y2="{iym(lb[1]):.1f}" stroke="#8b4513" stroke-width="2" stroke-dasharray="3,3"/>')
        s.append(f'<text x="{ix + 4}" y="{iy + iw - 8}" font-size="11" fill="#8b4513">T to Lb crosses a wall (knox-voice map window)</text>')
    # Table.
    cx, cy = 800, 110
    s.append(f'<text x="{cx}" y="{cy}" font-weight="bold">packets received of 3,000 (listener\'s own count); verdict of knox-voice\'s joint_judge</text>')
    colw = 195
    for j, (n, title) in enumerate(JOINS):
        s.append(f'<text x="{cx + 80 + colw * j + colw / 2:.0f}" y="{cy + 34}" text-anchor="middle" font-weight="bold">{title}</text>')
    for r, (pid, name) in enumerate(sorted(NAMES.items())):
        y = cy + 50 + 70 * r
        s.append(f'<text x="{cx}" y="{y + 30}" font-weight="bold" font-size="16">{name}</text>')
        for j, (n, _) in enumerate(JOINS):
            _, rx = players(os.path.join(run, f"J{n}-listeners.txt"))
            pairs, _ = verdict(os.path.join(run, f"J{n}-judge-by-knox-server.txt"))
            got = rx.get(pid, 0)
            p = pairs.get(name)
            why = p[3] if p else "?"
            ok = p[4] if p else "?"
            frac = got / 3000
            x = cx + 80 + colw * j
            fill = "#2b6cb0" if got else "#ddd"
            s.append(f'<rect x="{x + 6}" y="{y + 8}" width="{(colw - 12) * frac:.0f}" height="28" fill="{fill}"/>')
            s.append(f'<rect x="{x + 6}" y="{y + 8}" width="{colw - 12}" height="28" fill="none" stroke="#bbb"/>')
            s.append(f'<text x="{x + colw / 2:.0f}" y="{y + 27}" text-anchor="middle" fill="{"#fff" if frac > 0.5 else "#222"}">{got}</text>')
            s.append(f'<text x="{x + colw / 2:.0f}" y="{y + 52}" text-anchor="middle" font-size="11" fill="{"#2a7" if ok == "ok" else "#c33"}">{why} ({ok})</text>')
    for j, (n, _) in enumerate(JOINS):
        _, ok = verdict(os.path.join(run, f"J{n}-judge-by-knox-server.txt"))
        x = cx + 80 + colw * j
        s.append(f'<text x="{x + colw / 2:.0f}" y="{cy + 50 + 70 * 4 + 20}" text-anchor="middle" font-weight="bold" fill="{"#2a7" if ok else "#c33"}">{"JOINT RUN OK" if ok else "NOT OK / missing"}</text>')
    s.append(f'<text x="{cx}" y="{cy + 50 + 70 * 4 + 60}" fill="#555">Knox (J1, J3) stops Lb (behind a wall) and Lc (92 tiles, too quiet); stock (J2) sends both.</text>')
    s.append(f'<text x="{cx}" y="{cy + 50 + 70 * 4 + 80}" fill="#555">Ld at 130 tiles hears nothing under either rule. Same talker, same tone, same listeners in all three joins.</text>')
    s.append("</svg>")
    open(out, "w").write("\n".join(s))
    d = tempfile.mkdtemp()
    subprocess.run(["qlmanage", "-t", "-s", str(W), "-o", d, out], capture_output=True)
    made = os.path.join(d, os.path.basename(out) + ".png")
    if os.path.exists(made):
        png = out[:-4] + ".png"
        os.replace(made, png)
        subprocess.run(["sips", "-c", str(H), str(W), png], capture_output=True)
        print(png)


if __name__ == "__main__":
    main()
