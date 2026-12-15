# knox-frontdoor

One UDP port in front of several stock Project Zomboid servers, MIT. Written clean-room from
the problem statement.
- **Dependencies:** the plain relay is std only. `--features terminate` adds two:
  - the load client's RakNet (`knox_loadclient`, by path);
  - `polling` =3.11.0 (smol project, Apache-2.0 OR MIT; its tree is rustix, cfg-if and tracing),
    for readiness on the server sockets.
- **`unsafe`:** the crate root denies `unsafe_code` and `main.rs` forbids it. There are two
  exceptions, each one call with its SAFETY comment:
  - `src/priority.rs` raises the door's own thread priority;
  - `src/terminate/watch.rs` registers a server socket with the poller. Its `Watched` type owns
    the socket and removes it from the poller in `Drop`, before the socket closes.

```bash
cargo build --release -p knox-frontdoor
target/release/knox-frontdoor --listen 127.0.0.1:27600 --backend 127.0.0.1:27602 --backend 127.0.0.1:27604
```

- **Per client:** each new client source address (ip:port) gets its own upstream UDP socket toward
  one backend. The backend sees one ordinary RakNet peer per client (the upstream socket's
  address). No datagram is read or changed.
- **Pick:** `--rule least` (fewest live clients, the default), `rr`, or `fixed:N`.
- **Sticky:** a client keeps its backend while its mapping lives. A mapping with no datagram from
  its client for `--idle-s` (default 60) is dropped.
- **Report:** a `KNOX FRONTDOOR | ...` line every `--report-s` seconds (default 10): live and total
  clients, datagrams and bytes each way, and errors, per backend.
- **Threads:** one receive thread on the listen port (by default emptied without blocking every
  `--in-poll-us 250`; `0` is a blocking receive, which lost datagrams at 1,200 clients), one reaper, and for the way back
  `--poll-threads 2` (the default): two threads reading every upstream socket each millisecond.
  `--poll-threads 0` is the first build's blocking thread per socket, which crowded the game
  servers off the cores at 2 × 300 (docs/FRONTDOOR.md).
- **Control socket:** `--control <path>` is a Unix socket only its owner can reach (its folder
  must be the owner's and mode 700). `--control-udp 127.0.0.1:PORT` is opt-in and loopback only.
- **Re-route:** the control socket takes `route <upstream-port> <backend>`: the client a
  server knows by that upstream port goes to another backend from its next datagram on (for
  moving a player between region servers).

- **Terminate (C2), behind a cargo feature:** `cargo build --release -p knox-frontdoor --features
  terminate`, then `--terminate`. The door ends RakNet itself, so a player can be moved to another
  server with no disconnect. It runs the server side of RakNet toward each client, and its own
  RakNet client toward the player's server: the load client's clean-room RakNet
  (`~/knox-loadclient`, by path; only rust-load-client edits it). Its `raknet::server` faces the
  client. Every message goes on in the class and channel it came in. Control commands:
  - `players`: each player's server, online id and longest server-to-client gap;
  - `switch <player> <backend>`: log in there with the client's own login packets, then move the
    client's traffic;
  - `prepare <player> <backend>`: the same login, held after the login queue. LoginQueueDone and
    LoadPlayerProfile wait, because the new server reads the player's row only after them;
  - `go <player>`: release the held login, so the switch follows;
  - `detach <player>`: close the player's server session (it saves the player);
  - `detach-next <player>`: the same, right after that server's next message to the client
    (after 1 s at most);
  - `reset-gaps`: start a measured window.

  Without the feature the crate stays std only, and `--terminate` is refused.

  Terminate mode's 6.C switches, each on by default:
  - `--no-coalesce-acks`: one ACK per server datagram. By default ACKs are held up to 10 ms once
    the player is in the world.
  - `--no-send-as-you-go`: send to the clients only at the end of each pass.
  - `--no-readiness`: try a read on every server socket every pass. By default only the sockets
    reported readable are read (level-triggered).
  `../../layers.sh cross` runs it on real servers.

  `--trace FILE` writes one line per PZ message each way, per login step, command and switch.
  `tools/door-view.py TRACE OUT.svg` (Python standard library only) draws that as a timeline.
  - Lanes: one each for the client, the door and each server.
  - Ticks: every message, the replayed login, the replies held back, and the client messages
    dropped while detached.
  - The longest server-to-client gap is shaded.
  - Panels: a zoom on that gap, a zoom on the login on the new server with each message named,
    and a bar splitting the gap into its parts.
  - `layers.sh cross` makes one per run, in its kept folder.

  `tools/cross-handoff.py` is the hand-off `layers.sh cross` runs, in one process: `prepare`,
  `detach`, A's save (read every 10 ms), the row copied into B, then `go`. With `--mode serial`
  it runs `switch` after the copy instead.

Test: `cargo test -p knox-frontdoor`: one end-to-end test on loopback, run in both modes. It
checks both ways intact, the least-live split, stickiness, `route`, and idle reaping. Cost without a game server: `target/release/examples/swarm` (`--mode both|up|down`,
`--spread 1`, `--paths direct|door|both`; docs/FRONTDOOR.md "C1").

`../../layers.sh` runs it in front of real servers, and `../../docs/FRONTDOOR.md` has the
measurements and the design for moving players between region servers.
