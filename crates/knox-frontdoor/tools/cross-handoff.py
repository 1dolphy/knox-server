#!/usr/bin/env python3
"""One player's hand-off from server A to server B, for `layers.sh cross` (C2). Standard
library only, one process, so the harness adds as little as it can to the gap.

    python3 -I cross-handoff.py --ctl SOCKET-OR-PORT --player NAME --a-db A/players.db --b-db B/players.db
        --world-from knoxcross1 --world-to knoxcross2 [--backend 1] [--mode overlap|serial]
        [--vars FILE] [--detach-next]

overlap (the default):

1. `prepare NAME 1`: the door logs in on B with the client's own login packets, as far as the
   login queue.
2. `detach NAME`: the door closes A's session, so A saves the player. With `--detach-next`,
   `detach-next NAME`: the door closes it right after A's next message to the client, so the
   client's wait for a server update starts fresh instead of partway through A's idle time.
3. Every 10 ms, wait for A's save: `PRAGMA data_version` on our own connection changes when
   another connection (A) commits to the file, so a save is seen even when the player stood
   still and the position in the row is the same (17:29Z, the real client at the spawn point: a
   wait on the position alone ran into its 10 s timeout).
4. Copy the row into B's players.db with B's world name: A's row read on its own connection, then
   one write transaction on B alone (no ATTACH, which would also take a write lock on A's file,
   and A holds an open read right after its save). After the go it logs which locks others hold
   on each file. B must not hold a lock:
   KNOX_FERRIC_PLAYERDB_COMMIT=1.
5. `go NAME`: the door sends LoadPlayerProfile on B, so B reads the copied row now, and the door
   switches at B's ConnectedPlayer.

The login on B runs while A saves.

serial: steps 2 to 4, then `switch NAME 1`, so the whole login on B comes after the copy (the
14:58Z order).

Prints one line per step, with milliseconds from the first command. With `--vars`, it writes
`key=value` lines (r0, r1, rb0, copied, world_b) for the harness to read.

serve (the border, docs/BORDER.md): the door starts crossings itself and sends this helper
`cross <player> <from> <to>` datagrams; each runs in its own thread:

    python3 -I cross-handoff.py --serve PORT --ctl SOCKET-OR-PORT --db 0=A/players.db --db 1=B/players.db
        --world 0=knoxcross1 --world 1=knoxcross2 --log FILE

1. snapshot the player's row on <from> (x, y, data);
2. `detach-next <player>`: <from> saves the player;
3. wait until <from>'s row differs from the snapshot (5 ms polls; other players' saves commit
   to the same file, so `data_version` alone cannot tell), at most 2 s;
4. copy the row into <to>'s players.db with <to>'s world name, one copy per file at a time, in
   BEGIN EXCLUSIVE tries that never wait on a lock (`write_row`);
5. `go <player>`: the door's held login on <to> reads the row and the door switches.
On any failure after the detach, `abort <player>`: the door logs the player back in on <from>.
One line per crossing in the log: the times of each step in ms from the request.
"""
import threading
import socket
import sqlite3
import sys
import time


def one(con, sql, params):
    """The first row or None, reading every row so the statement is reset and holds no lock (A
    must be able to write while it is polled)."""
    rows = con.execute(sql, params).fetchall()
    return rows[0] if rows else None


def ctl_client(target):
    """A function that sends one control command to the door and returns its reply. `target` is
    the door's --control socket path (a Unix stream socket: one command per connection, the reply
    to the end of stream), or, for a door started with --control-udp, a port on 127.0.0.1."""
    if target.isdigit():
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.settimeout(4)
        port = int(target)

        def ask_udp(cmd):
            s.sendto(cmd.encode(), ("127.0.0.1", port))
            try:
                return s.recv(65536).decode()
            except OSError as e:
                return f"error no reply from the door ({e})"
        return ask_udp

    def ask_unix(cmd):
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
                c.settimeout(4)
                c.connect(target)
                c.sendall(cmd.encode() + b"\n")
                c.shutdown(socket.SHUT_WR)
                out = []
                while True:
                    b = c.recv(65536)
                    if not b:
                        break
                    out.append(b)
                return b"".join(out).decode(errors="replace")
        except OSError as e:
            return f"error no reply from the door ({e})"
    return ask_unix


def arg(name, default=None):
    a = sys.argv
    if name in a and a.index(name) + 1 < len(a):
        return a[a.index(name) + 1]
    if default is None:
        print(f"cross-handoff: {name} is required", file=sys.stderr)
        sys.exit(2)
    return default


def write_row(path, player, cols, row, budget=8.0):
    """Replace <player>'s row in <path>. Each try is BEGIN EXCLUSIVE with no busy wait: it gets
    the file only when no other connection holds even a read, and a failed try holds a lock only
    for the lock call itself. Then DELETE, INSERT, COMMIT under that lock. Tries every 10 ms, for
    at most <budget> s. Returns (tries, ms spent waiting).

    Why (runs 2 and 3, 19:40Z and 19:51Z): the file is in rollback-journal mode (the server sets
    JOURNAL_MODE=TRUNCATE), so a COMMIT waits for every open read to end.
    - Run 2, one write with a 5 s busy wait: we held RESERVED and then PENDING while waiting.
      PENDING stops every new read (the server's logins, our snapshots), and a server connection
      that already holds a read gets SQLITE_BUSY at once when it saves while we hold RESERVED. It
      lost 12 server saves (serverUpdateNetworkCharacterInt) and 26 copies.
    - Run 3, BEGIN IMMEDIATE tries: each try still held RESERVED for its statements (about 0.5 ms
      in 10), and one server save on A failed in that window."""
    t0 = time.monotonic()
    tries, last = 0, None
    while True:
        tries += 1
        b = sqlite3.connect(path, timeout=0, isolation_level=None)
        try:
            b.execute("BEGIN EXCLUSIVE")
            try:
                b.execute("DELETE FROM networkPlayers WHERE username=?", (player,))
                b.execute(f"INSERT INTO networkPlayers({cols}) VALUES ({','.join('?' * len(row))})", row)
                b.execute("COMMIT")
                return tries, (time.monotonic() - t0) * 1000.0
            except sqlite3.OperationalError:
                try:
                    b.execute("ROLLBACK")
                except sqlite3.Error:
                    pass
                raise
        except sqlite3.OperationalError as e:
            if "locked" not in str(e) and "busy" not in str(e):
                raise
            last = e
        finally:
            b.close()
        if time.monotonic() - t0 > budget:
            raise RuntimeError(f"{last}, {tries} tries in {budget:.0f} s; locks now: {probe(path)}")
        time.sleep(0.01)


def probe(path):
    """What other connections hold on this file, tried once each with no wait (a wait would hold
    RESERVED and PENDING against the server): BEGIN IMMEDIATE fails while another holds RESERVED or
    more (a write under way), BEGIN EXCLUSIVE while any holds SHARED (an open read)."""
    out = []
    for kind in ("IMMEDIATE", "EXCLUSIVE"):
        c = sqlite3.connect(path, timeout=0, isolation_level=None)
        try:
            c.execute(f"BEGIN {kind}")
            c.execute("ROLLBACK")
            out.append(f"{kind.lower()} free")
        except sqlite3.Error as e:
            out.append(f"{kind.lower()}: {e}")
        finally:
            c.close()
    return ", ".join(out)


def main():
    ctl = ctl_client(arg("--ctl"))
    player = arg("--player")
    a_db, b_db = arg("--a-db"), arg("--b-db")
    wfrom, wto = arg("--world-from"), arg("--world-to")
    backend = arg("--backend", "1")
    mode = arg("--mode", "overlap")
    vars_path = arg("--vars", "")
    if mode not in ("overlap", "serial"):
        print("cross-handoff: --mode is overlap or serial", file=sys.stderr)
        return 2
    t0 = time.monotonic()

    def ms():
        return (time.monotonic() - t0) * 1000.0

    def say(what):
        print(f"{time.strftime('%H:%M:%S', time.gmtime())}Z handoff t={ms():7.1f} ms | {what}", flush=True)

    q = "SELECT round(x,2)||','||round(y,2) FROM networkPlayers WHERE username=?"
    a = sqlite3.connect(a_db, timeout=5)
    row = one(a, q, (player,))
    a.commit()
    r0 = row[0] if row else ""

    def dv():
        return a.execute("PRAGMA data_version").fetchone()[0]

    v0 = dv()
    t0 = time.monotonic()
    if mode == "overlap":
        say(f"{ctl(f'prepare {player} {backend}')}")
    detach = "detach-next" if "--detach-next" in sys.argv else "detach"
    say(f"{ctl(f'{detach} {player}')} (A's row was at {r0 or 'none'})")
    r1, v1 = r0, v0
    # A's save thread passes every 500 ms, so a save comes within about 0.6 s of the detach. A
    # save that rewrites identical bytes is no commit and shows nothing, so the wait is capped
    # at 2 s and the copy then takes the row as it is.
    deadline = time.monotonic() + 2.0
    while v1 == v0 and r1 == r0 and time.monotonic() < deadline:
        time.sleep(0.01)
        try:
            v1 = dv()
            row = one(a, q, (player,))
            a.commit()
            r1 = row[0] if row else ""
        except sqlite3.Error:
            pass
    if v1 != v0 or r1 != r0:
        say(f"A saved {player} at {r1 or 'none'} ({'a commit by A' if v1 != v0 else 'the row moved'})")
    else:
        say(f"A did not commit in 2 s (row still {r0 or 'none'}); copying the row as it is")
    wa = one(a, "SELECT world FROM networkPlayers WHERE username=?", (player,))
    a.commit()
    a.close()
    world_b = (wa[0] if wa else "").replace(wfrom, wto)
    copied, rb0 = 0, ""
    cols = "world,username,steamid,playerIndex,name,x,y,z,worldversion,isDead,splitUsername,data"
    step = "read A's row"
    try:
        a = sqlite3.connect(a_db, timeout=5)
        row = one(a, f"SELECT {cols} FROM networkPlayers WHERE username=?", (player,))
        a.close()
        if row is None:
            raise sqlite3.Error(f"no row for {player} in A's players.db")
        row = (world_b,) + tuple(row[1:])
        b = sqlite3.connect(b_db, timeout=5, isolation_level=None)
        step = "BEGIN IMMEDIATE on B"
        b.execute("BEGIN IMMEDIATE")
        say("B's write lock taken")
        step = "DELETE and INSERT on B"
        b.execute("DELETE FROM networkPlayers WHERE username=?", (player,))
        b.execute(f"INSERT INTO networkPlayers({cols}) VALUES ({','.join('?' * 12)})", row)
        step = "COMMIT on B"
        b.execute("COMMIT")
        r = one(b, q, (player,))
        rb0 = r[0] if r else ""
        b.close()
        copied = 1 if rb0 else 0
        say(f"row copied to B ({world_b}) at {rb0 or 'none'}")
    except sqlite3.Error as e:
        say(f"copy into B's players.db failed at {step}: {e}")
    if mode == "overlap":
        say(f"{ctl(f'go {player}')}")
    else:
        say(f"{ctl(f'switch {player} {backend}')}")
    # After the go, off the critical path (each probe can wait 50 ms): who holds what on each file.
    say(f"locks held by others after the copy: A ({probe(a_db)}); B ({probe(b_db)})")
    if vars_path:
        with open(vars_path, "w") as f:
            f.write(f"r0={r0}\nr1={r1}\nrb0={rb0}\ncopied={copied}\nworld_b={world_b}\nmode={mode}\n")
    return 0


def args_all(name):
    a = sys.argv
    return [a[i + 1] for i in range(len(a) - 1) if a[i] == name]


def serve():
    port = int(arg("--serve"))
    ctl_target = arg("--ctl")
    dbs = {int(k): v for k, v in (x.split("=", 1) for x in args_all("--db"))}
    worlds = {int(k): v for k, v in (x.split("=", 1) for x in args_all("--world"))}
    log = open(arg("--log"), "a", buffering=1)
    lock = threading.Lock()
    wlock = {k: threading.Lock() for k in dbs}
    cols = "world,username,steamid,playerIndex,name,x,y,z,worldversion,isDead,splitUsername,data"
    snap_q = "SELECT x, y, data FROM networkPlayers WHERE username=?"

    def write(line):
        with lock:
            log.write(f"{time.strftime('%H:%M:%S', time.gmtime())}Z {line}\n")

    def cross(player, frm, to):
        t0 = time.monotonic()
        ms = lambda: (time.monotonic() - t0) * 1000.0
        ctl = ctl_client(ctl_target)

        step, detached, marks = "snapshot", False, []
        try:
            a = sqlite3.connect(dbs[frm], timeout=2)
            snap = one(a, snap_q, (player,))
            a.commit()
            step = "detach-next"
            r = ctl(f"detach-next {player}")
            marks.append(f"detach {ms():.1f}")
            if not r.startswith("ok"):
                raise RuntimeError(f"detach-next: {r}")
            detached = True
            step = "wait for the save"
            deadline = time.monotonic() + 2.0
            row, how = snap, "timeout 2 s, the row as it is"
            while time.monotonic() < deadline:
                try:
                    row = one(a, snap_q, (player,))
                    a.commit()
                except sqlite3.Error:
                    row = snap
                if row != snap:
                    how = "row changed"
                    break
                time.sleep(0.005)
            marks.append(f"saved {ms():.1f} ({how})")
            step = "read the row"
            full = one(a, f"SELECT {cols} FROM networkPlayers WHERE username=?", (player,))
            a.commit()
            a.close()
            if full is None:
                raise RuntimeError(f"no row for {player} on {frm}")
            w = full[0].replace(worlds[frm], worlds[to]) if frm in worlds and to in worlds else full[0]
            step = "copy"
            q0 = ms()
            with wlock[to]:
                q1 = ms()
                tries, waited = write_row(dbs[to], player, cols, (w,) + tuple(full[1:]))
            marks.append(f"copied {ms():.1f} at {full[5]:.1f},{full[6]:.1f} ({tries} tries, {waited:.1f} ms, {q1 - q0:.1f} ms queued)")
            step = "go"
            r = ctl(f"go {player}")
            marks.append(f"go {ms():.1f}")
            if not r.startswith("ok"):
                raise RuntimeError(f"go: {r}")
            write(f"cross {player} {frm}->{to} ok | {' | '.join(marks)}")
        except Exception as e:  # noqa: BLE001 (any failure ends the crossing)
            r = ctl(f"abort {player}")
            write(f"cross {player} {frm}->{to} FAILED at {step} ({'after' if detached else 'before'} the detach): {e} | {' | '.join(marks)} | abort: {r}")

    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port))
    write(f"serving on {port}: dbs {dbs}, worlds {worlds}")
    while True:
        data, _ = s.recvfrom(512)
        w = data.decode(errors="replace").split()
        if len(w) == 4 and w[0] == "cross":
            threading.Thread(target=cross, args=(w[1], int(w[2]), int(w[3])), daemon=True).start()
        elif w[:1] == ["quit"]:
            write("quit")
            return 0
        else:
            write(f"unknown request {w}")


if __name__ == "__main__":
    sys.exit(serve() if "--serve" in sys.argv else main())
