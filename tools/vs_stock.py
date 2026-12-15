#!/usr/bin/env python3
"""The release gate's server pairs: the stock dedicated server against the same server with
knox-ferric's fixes on, from the folders vs-stock-series-1.sh leaves.

    python3 tools/vs_stock.py DIR OUT.svg            # DIR holds stock-<n>-<x>/ and knox-<n>-<x>/
    python3 tools/vs_stock.py --selftest

Prints one markdown row per run and writes OUT.svg and, through qlmanage, OUT.png beside it.
Per run: world update median / p99 / worst and late ticks (knox_ferric.results, the server's own
clock), the server's peak resident memory (ps.txt), the client's loss, round trip and longest
silence (client-summary.txt), and the machine's UDP drops during the run (drops.txt).
"""
import os
import re
import subprocess
import sys


def results(path):
    out = {}
    try:
        for line in open(path):
            k, _, v = line.strip().partition("=")
            out[k] = v
    except OSError:
        pass
    return out


def bucket_hi(s):
    """A round-trip bucket "10-12" as its upper edge in ms."""
    return float(s.split("-")[-1])


def read_run(d):
    r = results(os.path.join(d, "knox_ferric.results"))
    row = {"name": os.path.basename(d.rstrip("/")), "ok": bool(r)}
    f = lambda k: float(r[k]) if r.get(k) not in (None, "") else None
    row["median_ms"] = f("server_update_median_us") and f("server_update_median_us") / 1000
    row["p99_ms"] = f("server_update_p99_us") and f("server_update_p99_us") / 1000
    row["max_ms"] = f("server_update_max_us") and f("server_update_max_us") / 1000
    row["period_median_ms"] = f("server_period_median_us") and f("server_period_median_us") / 1000
    row["period_p99_ms"] = f("server_period_p99_us") and f("server_period_p99_us") / 1000
    row["ticks"] = int(f("server_ticks_measured") or 0)
    row["late"] = int(f("server_ticks_late_over_110ms") or 0)
    row["players_min"] = int(f("server_players_measured_min") or 0)
    rss = []
    try:
        for line in open(os.path.join(d, "ps.txt")):
            m = re.match(r"t=\d+s server\s+\d+\s+[\d.]+\s+(\d+)", line)
            if m:
                rss.append(int(m.group(1)))
    except OSError:
        pass
    row["rss_gib"] = max(rss) / 1048576 if rss else None
    row.update(lost=None, lost_pct=None, nakd=None, resends=None, rtt_p50=None, rtt_p99=None, gap_p50=None, gap_p99=None, gap_max=None,
               reached=None, asked=None, outcomes="")
    steady = []
    try:
        for line in open(os.path.join(d, "client-summary.txt")):
            m = re.search(r"\| link \|.*lost_back=(\d+) \(([\d.]+)%\) nakd_in=(\d+) .*resends=(\d+)", line)
            if m:
                row.update(lost=int(m.group(1)), lost_pct=float(m.group(2)), nakd=int(m.group(3)), resends=int(m.group(4)))
            m = re.search(r"\| gaps \|.*p50=(\d+) p99=(\d+) max=(\d+) ms", line)
            if m:
                row.update(gap_p50=int(m.group(1)), gap_p99=int(m.group(2)), gap_max=int(m.group(3)))
            m = re.search(r"\| done \| clients=(\d+) reached_world=(\d+).*outcomes=(\{.*\})", line)
            if m:
                row.update(asked=int(m.group(1)), reached=int(m.group(2)), outcomes=m.group(3))
            m = re.search(r"\| t=\d+s \|.*in_world=(\d+) closed=0 .*rtt_ms n=\d+ p50=([\d-]+) p99=([\d-]+)", line)
            if m and int(m.group(1)) > 0:
                # The same report's own 10 s of link counters (a client stopped by the probe prints no end lines).
                q = re.search(r"period: lost_back=(\d+) \([\d.]+%\) nakd_in=(\d+) \([\d.]+%\) resends=(\d+) late_in=\d+ numbered in=(\d+)", line)
                per = tuple(int(v) for v in q.groups()) if q else (0, 0, 0, 0)
                steady.append((int(m.group(1)), bucket_hi(m.group(2)), bucket_hi(m.group(3))) + per)
    except OSError:
        pass
    # Round trip once everyone is in: the last 10 reports with the most players in the world.
    if steady:
        top = max(s[0] for s in steady)
        last = [s for s in steady if s[0] == top][-10:]
        row["rtt_p50"] = sorted(s[1] for s in last)[len(last) // 2]
        row["rtt_p99"] = max(s[2] for s in last)
        if row["lost"] is None:
            # No end lines: the link counters summed over every report with everyone in the world.
            full = [s for s in steady if s[0] == top]
            row["lost"], row["nakd"], row["resends"] = (sum(s[i] for s in full) for i in (3, 4, 5))
            numbered = sum(s[6] for s in full)
            row["lost_pct"] = 100.0 * row["lost"] / numbered if numbered else None
            row["numbered"] = numbered
    try:
        row["drops"] = int(open(os.path.join(d, "drops.txt")).read().split("=")[1])
    except (OSError, IndexError, ValueError):
        row["drops"] = None
    return row


def fmt(v, digits=1):
    return "—" if v is None else f"{v:.{digits}f}"


def table(rows):
    lines = ["| Run | Players in (min over the ticks) | Update median ms | p99 ms | worst ms | Loop period median / p99 ms | Late ticks | Server peak memory GiB | Client: lost / NAKed / resends | Round trip p50 / p99 ms (upper edge) | Longest silence p50 / p99 / max ms | Machine UDP drops |",
             "|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in rows:
        lines.append(
            f"| {r['name']} | {r['players_min']} of {r['asked'] if r['asked'] is not None else '—'} | {fmt(r['median_ms'])} | {fmt(r['p99_ms'])} | {fmt(r['max_ms'])} | "
            f"{fmt(r['period_median_ms'])} / {fmt(r['period_p99_ms'])} | {r['late']} of {r['ticks']} | {fmt(r['rss_gib'])} | "
            f"{r['lost'] if r['lost'] is not None else '—'} ({fmt(r['lost_pct'], 3)}%) / {r['nakd'] if r['nakd'] is not None else '—'} / {r['resends'] if r['resends'] is not None else '—'} | "
            f"{fmt(r['rtt_p50'], 0)} / {fmt(r['rtt_p99'], 0)} | {r['gap_p50'] if r['gap_p50'] is not None else '—'} / {r['gap_p99'] if r['gap_p99'] is not None else '—'} / {r['gap_max'] if r['gap_max'] is not None else '—'} | {r['drops'] if r['drops'] is not None else '—'} |")
    return "\n".join(lines)


def svg(rows, out, title):
    W, H, L, R, T, B = 1400, 760, 90, 40, 120, 150
    rows = [r for r in rows if r["ok"] and r["median_ms"] is not None]
    ymax = max(120.0, max(r["max_ms"] for r in rows) * 1.05)
    slot = (W - L - R) / max(1, len(rows))

    def y(v):
        return T + (H - T - B) * (1 - v / ymax)

    o = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" font-family="Helvetica, Arial" font-size="14">',
         f'<rect width="{W}" height="{H}" fill="#fcfcfa"/>',
         f'<text x="{L}" y="40" font-size="24" font-weight="bold">{title}</text>',
         f'<text x="{L}" y="66" fill="#444">The server\'s world update per tick, ms. Bar: median. Whisker: p99. Dot: the worst tick. One bar per run; grey is stock, blue is with the fixes.</text>',
         f'<text x="{L}" y="88" fill="#444">The tick is due every 100 ms (10 Hz); a tick is late when its loop period passes 110 ms. Under each bar: late ticks, and the client\'s longest silence (p99).</text>']
    step = 20 if ymax <= 300 else 50 if ymax <= 800 else 100
    for v in range(0, int(ymax) + 1, step):
        o.append(f'<line x1="{L}" x2="{W - R}" y1="{y(v):.1f}" y2="{y(v):.1f}" stroke="#e6e6e6"/>')
        o.append(f'<text x="{L - 8}" y="{y(v) + 5:.1f}" text-anchor="end" fill="#777">{v}</text>')
    o.append(f'<line x1="{L}" x2="{W - R}" y1="{y(100):.1f}" y2="{y(100):.1f}" stroke="#c0392b" stroke-dasharray="6 5"/>')
    o.append(f'<text x="{W - R - 4}" y="{y(100) - 6:.1f}" text-anchor="end" fill="#c0392b">100 ms: the tick period</text>')
    for i, r in enumerate(rows):
        stock = r["name"].startswith("stock")
        col = "#8a8f98" if stock else "#1f6fd1"
        cx = L + slot * (i + 0.5)
        bw = min(70, slot * 0.55)
        o.append(f'<rect x="{cx - bw / 2:.1f}" y="{y(r["median_ms"]):.1f}" width="{bw:.1f}" height="{y(0) - y(r["median_ms"]):.1f}" fill="{col}"/>')
        o.append(f'<line x1="{cx:.1f}" x2="{cx:.1f}" y1="{y(r["median_ms"]):.1f}" y2="{y(r["p99_ms"]):.1f}" stroke="#222" stroke-width="2"/>')
        o.append(f'<line x1="{cx - 12:.1f}" x2="{cx + 12:.1f}" y1="{y(r["p99_ms"]):.1f}" y2="{y(r["p99_ms"]):.1f}" stroke="#222" stroke-width="2"/>')
        o.append(f'<circle cx="{cx:.1f}" cy="{y(r["max_ms"]):.1f}" r="4" fill="#c0392b"/>')
        o.append(f'<text x="{cx:.1f}" y="{y(r["median_ms"]) - 6 if r["p99_ms"] - r["median_ms"] > ymax * 0.06 else y(r["p99_ms"]) - 8:.1f}" text-anchor="middle" fill="#111" font-weight="bold">{r["median_ms"]:.0f}</text>')
        o.append(f'<text x="{cx:.1f}" y="{H - B + 22}" text-anchor="middle" fill="#111">{r["name"]}</text>')
        o.append(f'<text x="{cx:.1f}" y="{H - B + 42}" text-anchor="middle" fill="#555">p99 {r["p99_ms"]:.0f}, worst {r["max_ms"]:.0f}</text>')
        late_col = "#c0392b" if r["late"] else "#2a9d5b"
        o.append(f'<text x="{cx:.1f}" y="{H - B + 62}" text-anchor="middle" fill="{late_col}">late {r["late"]} of {r["ticks"]}</text>')
        gap = "—" if r["gap_p99"] is None else f'{r["gap_p99"]} ms'
        o.append(f'<text x="{cx:.1f}" y="{H - B + 82}" text-anchor="middle" fill="#555">silence p99 {gap}</text>')
        o.append(f'<text x="{cx:.1f}" y="{H - B + 102}" text-anchor="middle" fill="#555">{r["players_min"]} players in</text>')
    o.append("</svg>")
    open(out, "w").write("\n".join(o))
    png_dir = os.path.dirname(os.path.abspath(out))
    subprocess.run(["qlmanage", "-t", "-s", str(W), "-o", png_dir, out], capture_output=True)
    made = out + ".png"
    png = os.path.splitext(out)[0] + ".png"
    if os.path.exists(made):
        os.replace(made, png)
        subprocess.run(["sips", "-c", str(H), str(W), png], capture_output=True)
    return png


def order(name):
    m = re.match(r"(stock|knox)-(\d+)-(\w+)", name)
    return (int(m.group(2)), m.group(3), 0 if m.group(1) == "stock" else 1) if m else (10 ** 9, name, 0)


def selftest():
    import tempfile
    with tempfile.TemporaryDirectory() as t:
        d = os.path.join(t, "stock-64-a")
        os.mkdir(d)
        open(os.path.join(d, "knox_ferric.results"), "w").write(
            "server_update_median_us=54700.0\nserver_update_p99_us=98000.0\nserver_update_max_us=150000.0\nserver_period_median_us=100000\n"
            "server_period_p99_us=120000\nserver_ticks_measured=1000\nserver_ticks_late_over_110ms=37\nserver_players_measured_min=64\n")
        open(os.path.join(d, "ps.txt"), "w").write("t=0s server 1 10.0 1048576\nt=15s server 1 10.0 3145728\nt=15s fake total rss_kb=9 players_in=64\n")
        open(os.path.join(d, "client-summary.txt"), "w").write(
            "KNOX LOADCLIENT | t=10s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=64 closed=0 | x | rtt_ms n=5 p50=1-2 p99=10-12 max=1-2 | y\n"
            "KNOX LOADCLIENT | t=20s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=64 closed=0 | x | rtt_ms n=5 p50=2-3 p99=20-25 max=1-2 | y\n"
            "KNOX LOADCLIENT | t=30s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=63 closed=0 | x | period: lost_back=9 (0.1%) nakd_in=9 (0.1%) resends=9 late_in=0 numbered in=100 out=5 | rtt_ms n=5 p50=1-2 p99=10-12 max=1-2 | y\n"
            "KNOX LOADCLIENT | done | clients=64 reached_world=64 in_world_peak=64 | outcomes={\"stopped at end of run\": 64}\n"
            "KNOX LOADCLIENT | link | whole run, every player: lost_back=7 (0.125%) nakd_in=3 (0.001%) resends=4 late_in=0\n"
            "KNOX LOADCLIENT | gaps | longest server-to-client PZ silence per player in the world: n=64 p50=249 p99=507 max=522 ms\n")
        open(os.path.join(d, "drops.txt"), "w").write("udp_drops_full_buffers=12\n")
        r = read_run(d)
        want = dict(median_ms=54.7, p99_ms=98.0, max_ms=150.0, ticks=1000, late=37, players_min=64, rss_gib=3.0, lost=7, lost_pct=0.125,
                    nakd=3, resends=4, rtt_p50=3.0, rtt_p99=25.0, gap_p50=249, gap_p99=507, gap_max=522, reached=64, asked=64, drops=12)
        bad = {k: (r.get(k), v) for k, v in want.items() if r.get(k) != v}
        assert not bad, bad
        # Control: a run folder with no results is not drawn and reads as not ok.
        e = os.path.join(t, "knox-64-a")
        os.mkdir(e)
        assert read_run(e)["ok"] is False
        # A client the probe stopped prints no end lines: loss comes from the reports with everyone in.
        open(os.path.join(e, "client-summary.txt"), "w").write(
            "KNOX LOADCLIENT | t=10s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=63 closed=0 | x | period: lost_back=50 (0.1%) nakd_in=50 (0.1%) resends=50 late_in=0 numbered in=999 out=5 | rtt_ms n=5 p50=1-2 p99=10-12 max=1-2 | y\n"
            "KNOX LOADCLIENT | t=20s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=64 closed=0 | x | period: lost_back=2 (0.1%) nakd_in=1 (0.1%) resends=3 late_in=0 numbered in=1000 out=5 | rtt_ms n=5 p50=1-2 p99=10-12 max=1-2 | y\n"
            "KNOX LOADCLIENT | t=30s | connecting=0 login=0 queued=0 profile=0 creating=0 joining=0 in_world=64 closed=0 | x | period: lost_back=4 (0.1%) nakd_in=0 (0.1%) resends=1 late_in=0 numbered in=1000 out=5 | rtt_ms n=5 p50=1-2 p99=10-12 max=1-2 | y\n")
        r2 = read_run(e)
        assert (r2["lost"], r2["nakd"], r2["resends"], r2["numbered"]) == (6, 1, 4, 2000) and abs(r2["lost_pct"] - 0.3) < 1e-9, r2
        assert order("stock-64-a") < order("knox-64-a") < order("stock-250-a")
    print("vs_stock selftest OK (19 fields read; an empty run folder is not ok; loss without end lines counts only the full-house reports)")


def main():
    if sys.argv[1] == "--selftest":
        return selftest()
    src, out = sys.argv[1], sys.argv[2]
    title = sys.argv[3] if len(sys.argv) > 3 else "Stock dedicated server against the same server with the Knox fixes on"
    names = sorted((n for n in os.listdir(src) if re.match(r"(stock|knox)-\d+-\w+$", n) and os.path.isdir(os.path.join(src, n))), key=order)
    rows = [read_run(os.path.join(src, n)) for n in names]
    print(table(rows))
    for r in rows:
        if r["outcomes"]:
            print(f"- {r['name']}: reached the world {r['reached']} of {r['asked']}; outcomes {r['outcomes']}")
    print("wrote", svg(rows, out, title))


if __name__ == "__main__":
    main()
