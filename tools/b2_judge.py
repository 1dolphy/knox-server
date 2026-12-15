#!/usr/bin/env python3
"""B2 judge: does a real client show Knox's zombies where Knox put them?

  tools/b2_judge.py <server log> <client log> [tolerance tiles, default 0.05]

The server log (knox-ferric, KNOX_FERRIC_KNOX_ZOMBIE_LOG) has one line per Knox zombie per
snapshot: `seq unix_ms id x y z state`. The client log (knox-client, KNOX_CLIENT_ZOMBIE_LOG) has
`snap seq client_ms n` when a snapshot is applied, and `obs seq client_ms online_id x y z ours`
for every zombie the client had within 80 tiles of its player, read before the next update (what
the previous frame rendered after snapshot seq was applied).

For every observed seq after the first 30, every Knox zombie in that seq is matched to the nearest
observed zombie. Walking pairs are those where the Knox zombie moved more than the tolerance
since the previous snapshot. PASS when at least 100 seqs were observed, at least 95% of all pairs
and of walking pairs are within the tolerance, there are at least 100 walking pairs, and the
walking pairs matched against Knox's positions one snapshot earlier score under 50% (standing
zombies cannot tell a stale client from a fresh one; walking ones can).

Why 0.05 tiles: the client puts each zombie exactly at Knox's position (an f32 off the wire; the
server log rounds to 1e-4), so a shown zombie should be within about 1e-4 of Knox's position. A
walking Knox zombie moves 0.05-0.15 tiles per 10 Hz snapshot, so a client one snapshot behind
fails for walking zombies. The shift control below shows that.

Controls printed alongside:
- shift: the same match against Knox's positions 10 snapshots earlier (must score far lower while
  zombies walk, or the judge cannot tell timing apart);
- the run with the client mod's driver off (KNOX_CLIENT_ZOMBIE_DRIVE=0) is judged with the same
  command and must FAIL.
"""
import math
import sys
from collections import defaultdict


def load_server(path):
    snaps = defaultdict(list)
    ms = {}
    with open(path) as f:
        for line in f:
            p = line.split()
            if len(p) != 7:
                continue
            seq, t, zid = int(p[0]), int(p[1]), int(p[2])
            snaps[seq].append((zid, float(p[3]), float(p[4]), int(p[5])))
            ms[seq] = t
    return snaps, ms


def load_client(path):
    obs = defaultdict(list)
    applied = {}
    summary = []
    with open(path) as f:
        for line in f:
            p = line.split()
            if not p:
                continue
            if p[0] == "snap" and len(p) == 4:
                applied[int(p[1])] = int(p[2])
            elif p[0] == "obs" and len(p) == 8:
                obs[int(p[1])].append((float(p[4]), float(p[5]), float(p[6]), int(p[7])))
            elif p[0] == "#":
                summary.append(line.strip())
    return obs, applied, summary


def walking(server, s, tol):
    prev = {k[0]: k for k in server.get(s - 1, [])}
    return {k[0] for k in server.get(s, []) if k[0] in prev and math.hypot(k[1] - prev[k[0]][1], k[2] - prev[k[0]][2]) > tol}


def score(server, obs, seqs, shift, tol, only_walking=False):
    pairs = matched = 0
    dists = []
    for s in seqs:
        ks = server.get(s - shift)
        if not ks:
            continue
        if only_walking:
            w = walking(server, s, tol)
            ks = [k for k in ks if k[0] in w]
        seen = obs[s]
        for (_, kx, ky, kz) in ks:
            d = min((math.hypot(x - kx, y - ky) for (x, y, z, _) in seen if abs(z - kz) < 0.5), default=math.inf)
            pairs += 1
            dists.append(d)
            if d <= tol:
                matched += 1
    return pairs, matched, sorted(dists)


def q(v, f):
    if not v:
        return float("nan")
    return v[min(len(v) - 1, int((len(v) - 1) * f))]


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        return 2
    tol = float(sys.argv[3]) if len(sys.argv) > 3 else 0.05
    server, sms = load_server(sys.argv[1])
    obs, applied, summary = load_client(sys.argv[2])
    seqs = sorted(s for s in obs if s in server)
    seqs = seqs[30:]
    pairs, matched, d = score(server, obs, seqs, 0, tol)
    sp, sm, _ = score(server, obs, seqs, 10, tol)
    wp, wm, _ = score(server, obs, seqs, 0, tol, only_walking=True)
    w1p, w1m, _ = score(server, obs, seqs, 1, tol, only_walking=True)
    ours = sum(1 for s in seqs for o in obs[s] if o[3])
    allobs = sum(len(obs[s]) for s in seqs)
    lat = sorted(applied[s] - sms[s] for s in seqs if s in applied and s in sms)
    share = matched / pairs if pairs else 0.0
    wshare = wm / wp if wp else 0.0
    w1share = w1m / w1p if w1p else 1.0
    ok = len(seqs) >= 100 and share >= 0.95 and wp >= 100 and wshare >= 0.95 and w1share < 0.5
    print(f"B2 judge: {'PASS' if ok else 'FAIL'} (tolerance {tol} tiles)")
    print(f"  seqs observed and judged: {len(seqs)} (server snapshots {len(server)}, client applied {len(applied)})")
    print(f"  Knox zombies matched: {matched} of {pairs} ({100 * share:.1f}%); distance median {q(d, .5):.5f}, p99 {q(d, .99):.5f}, max {q(d, 1):.5f}")
    print(f"  shift control (Knox 10 snapshots earlier): {sm} of {sp} ({100 * sm / sp if sp else 0:.1f}%)")
    print(f"  walking pairs matched: {wm} of {wp} ({100 * wshare:.1f}%); one snapshot late: {w1m} of {w1p} ({100 * w1share:.1f}%)")
    print(f"  observed zombies near the player: {allobs}, of them created by knox-client: {ours}")
    if lat:
        print(f"  server send to client apply, ms: median {q(lat, .5)}, p99 {q(lat, .99)}, max {lat[-1]}")
    for line in summary:
        print(f"  client {line}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
