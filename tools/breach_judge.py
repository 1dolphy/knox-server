#!/usr/bin/env python3
"""Breach judge: did Knox's zombies only cross doors and windows the client's own world shows broken?

knox-ferric (server, KNOX_FERRIC_KNOX_BREACH_SYNC=1) breaks in the game every door or window
Knox's zombies break in knox-sim. knox-client logs, from the client's own world, each door or
window edge a shown Knox zombie crosses (`cross`, `diagA`/`diagB`) or thumps (`thump`):

    edge <seq> <client ms> <knox id> <x> <y> <z> <N|W> <tag> <kind> <state>

An edge is an opening when the client ever saw a door or window on it, or the server's log says
Knox broke one there. A crossing of an opening must read passable at that moment (nothing there,
a smashed, open or destroyed window, an open or destroyed door). A diagonal step is closed only
if both ways round are.

PASS needs: at least one crossing of an opening; none closed, none unread; and the control: at
least one crossed opening the client saw closed (an intact window or closed door) earlier in the
run, so the reading can see a closed edge and this one changed in the client's world. Without
that the run cannot fail and is INVALID.

Usage: breach_judge.py <knox_client log> [server ferric.log]
       breach_judge.py --selftest
"""

import re
import sys
from collections import defaultdict

PASSABLE = {
    ("none", "-"),
    ("window", "smashed"),
    ("window", "open"),
    ("window", "destroyed"),
    ("door", "open"),
    ("door", "destroyed"),
}
CLOSED = {("window", "intact"), ("door", "closed")}
BREACH = re.compile(r"breach (door|window) ([NW]) at (-?\d+),(-?\d+),(-?\d+) unix_ms (\d+): (\w+)")


def load_client(lines):
    edges = []
    for line in lines:
        p = line.split()
        if len(p) != 11 or p[0] != "edge":
            continue
        seq, ms, zid = int(p[1]), int(p[2]), int(p[3])
        key = (int(p[4]), int(p[5]), int(p[6]), p[7])
        edges.append((ms, seq, zid, key, p[8], (p[9], p[10])))
    return edges


def load_server(lines):
    out = []
    for line in lines:
        m = BREACH.search(line)
        if m:
            kind, side, x, y, z, ms, what = m.groups()
            out.append(((int(x), int(y), int(z), side), kind, int(ms), what))
    return out


def judge(edges, breaches):
    openings = {k for (_, _, _, k, _, st) in edges if st[0] in ("window", "door")}
    openings |= {b[0] for b in breaches}
    first_closed = {}
    for ms, _, _, k, _, st in edges:
        if st in CLOSED:
            first_closed.setdefault(k, ms)

    # Crossings: one per cardinal line; diagonal lines grouped by (seq, id).
    crossings = []  # (ms, keys, closed, unread)
    diag = defaultdict(lambda: {"diagA": [], "diagB": []})
    for ms, seq, zid, k, tag, st in edges:
        if tag == "cross":
            crossings.append((ms, [k], st in CLOSED, st not in PASSABLE and st not in CLOSED))
        elif tag in ("diagA", "diagB"):
            diag[(seq, zid, ms)][tag].append((k, st))
    for (seq, zid, ms), ways in diag.items():
        keys = [k for w in ways.values() for k, _ in w]
        closed = all(any(st in CLOSED for _, st in w) for w in ways.values() if w) and all(ways.values())
        unread = any(st not in PASSABLE and st not in CLOSED for w in ways.values() for _, st in w)
        crossings.append((ms, keys, closed, unread))

    over = [c for c in crossings if any(k in openings for k in c[1])]
    closed = [c for c in over if c[2]]
    unread = [c for c in over if c[3]]
    seen_closed_first = sorted({k for c in over for k in c[1] if k in first_closed and first_closed[k] < c[0]})

    reasons = []
    if not over:
        reasons.append("INVALID: no Knox zombie crossed a door or window edge")
    if over and not seen_closed_first:
        reasons.append("INVALID (control): no crossed opening was seen closed earlier, so this run could not fail")
    if closed:
        reasons.append(f"FAIL: {len(closed)} crossing(s) through a door or window the client shows closed")
    if unread:
        reasons.append(f"FAIL: {len(unread)} crossing(s) the client could not read")
    verdict = "FAIL" if any(r.startswith("FAIL") for r in reasons) else "INVALID" if reasons else "PASS"
    return verdict, reasons, {
        "edge_lines": len(edges),
        "openings": len(openings),
        "crossings": len(crossings),
        "crossings_over_openings": len(over),
        "closed_crossings": len(closed),
        "unread_crossings": len(unread),
        "crossed_openings_seen_closed_first": len(seen_closed_first),
        "server_breaches": len(breaches),
    }, seen_closed_first, first_closed


def report(edges, breaches):
    verdict, reasons, stats, seen, first_closed = judge(edges, breaches)
    for k, v in stats.items():
        print(f"{k}={v}")
    for k in seen:
        passable = [ms for ms, _, _, kk, _, st in edges if kk == k and st in PASSABLE and ms > first_closed[k]]
        server = [b for b in breaches if b[0] == k]
        line = f"edge {k}: client saw closed at {first_closed[k]}"
        if passable:
            line += f", passable at {passable[0]}"
        if server:
            line += f"; server broke it ({server[0][1]}, {server[0][3]}) at {server[0][2]}"
            if passable:
                line += f", client saw it {passable[0] - server[0][2]} ms later (clocks of one machine)"
        print(line)
    for r in reasons:
        print(r)
    print(f"verdict={verdict}")
    return verdict


def selftest():
    k = (1000, 1999, 0, "N")
    thump = f"edge 10 1000 5 1000 1999 0 N thump window intact"
    good = [thump, "edge 30 3000 5 1000 1999 0 N cross window smashed"]
    srv = ["knox-ferric: knox zombies: breach window N at 1000,1999,0 unix_ms 2500: smashed (game before window_intact, after window_smashed)"]
    assert judge(load_client(good), load_server(srv))[0] == "PASS"
    # Sync off: the client still shows the window intact when the zombie walks through.
    assert judge(load_client([thump, "edge 30 3000 5 1000 1999 0 N cross window intact"]), [])[0] == "FAIL"
    # A blind reading (never closed): the run cannot fail.
    assert judge(load_client(["edge 30 3000 5 1000 1999 0 N cross window smashed"]), [])[0] == "INVALID"
    # A destroyed door is gone from its square: crossing reads `none -`, the server log names it.
    door = ["edge 10 1000 6 1000 2002 0 N thump door closed", "edge 40 4000 6 1000 2002 0 N cross none -"]
    assert judge(load_client(door), [])[0] == "PASS"
    # Diagonal: closed only when both ways are; one open way passes, two closed fail.
    diag_ok = [thump, "edge 30 3000 5 1000 1999 0 N diagA window intact", "edge 30 3000 5 1000 1999 0 W diagA none -",
               "edge 30 3000 5 999 1999 0 W diagB none -", "edge 30 3000 5 999 1999 0 N diagB none -"]
    assert judge(load_client(diag_ok), [])[0] == "PASS"
    diag_bad = [thump, "edge 30 3000 5 1000 1999 0 N diagA window intact", "edge 30 3000 5 1000 1999 0 W diagA none -",
                "edge 30 3000 5 999 1999 0 W diagB none -", "edge 30 3000 5 1000 1999 0 N diagB window intact"]
    assert judge(load_client(diag_bad), [])[0] == "FAIL"
    # No crossing of an opening at all: INVALID, not PASS.
    assert judge(load_client([thump]), [])[0] == "INVALID"
    # A closed crossing fails even when the control is missing.
    assert judge(load_client(["edge 30 3000 5 1000 1999 0 N cross window intact"]), [])[0] == "FAIL"
    # Crossing an unread edge fails.
    assert judge(load_client([thump, "edge 30 3000 5 1000 1999 0 N cross unread -"]), [])[0] == "FAIL"
    print("selftest ok (PASS, sync-off FAIL, blind INVALID, door PASS, diagonal PASS/FAIL, no-crossing INVALID, unread FAIL)")


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        selftest()
        sys.exit(0)
    if len(sys.argv) not in (2, 3):
        print(__doc__)
        sys.exit(2)
    with open(sys.argv[1]) as f:
        e = load_client(f)
    b = []
    if len(sys.argv) == 3:
        with open(sys.argv[2], errors="replace") as f:
            b = load_server(f)
    sys.exit(0 if report(e, b) == "PASS" else 1)
