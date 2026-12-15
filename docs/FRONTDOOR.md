# The front door: several servers behind one port

Status: 2026-11-29 (C1 added 14:20Z). Built: `crates/knox-frontdoor` (std only,
no unsafe code but one priority call: the crate root is `#![deny(unsafe_code)]` with one
named `#[allow(unsafe_code)]` on `priority::raise_this_thread`, `main.rs` keeps `forbid`, MIT) and `./layers.sh`. Every number below is from a run named here.
Raw outputs are in `<notes>/knox-server-runs/` (`layers-*.txt`, `frontdoor-swarm.txt`,
`frontdoor-c1.txt`) and `sandbox/layers/`
(`<notes>` is the shared notes folder named in `HANDOFF.md`).

## Short answer

**600 players on two stock 42.22.2 servers, through one UDP port, at 10 Hz:**
- Each server had all 300 of its players on every measured tick.
- World update median 59.1 and 55.5 ms, p99 103.0 and 100.3 ms; 4 and 5 of 300 ticks late.
- The front door, with 2 polling threads, used 1.05 cores, 5 threads and 1.8 MB for 43,000
  datagrams a second each way. It refused nothing and made no errors.
- RakNet needs no change: the door is a plain per-client NAT relay and never reads a datagram.

**The controls:**
- **The same 2 × 300 with no door:** 48.2 / 49.7 ms medians, 2 and 4 late. So the door costs
  each server 7–9 ms of median here, on a machine it shares with them.
- **1 × 300 with no door** (the control asked for): 39.6 ms median, 1 late. So two servers
  sharing the machine cost each about 9 ms.
- **The door's first build** (a blocking thread per client) **did not hold.** 2.7 cores and 603
  threads crowded the servers off the cores: 91 ms medians, 175 and 152 of 300 late.

**1,200 clients (C1, swarm, no game server; section "C1" below):**
- **Each direction alone at the real 80 datagrams a second: 0 lost through one door.**
  - Client to server: 3 of 3 runs. The door used 0.71–0.95 cores.
  - Server to client: 2 of 2 runs. The door used 1.30–1.38 cores.
  - Either way: 2.5 MB and 5 threads.
- **That took one change:** the door now reads its public port without blocking, emptying it
  every 250 µs. The blocking receive lost datagrams in 3 of 6 runs at the same load
  (2.9–12.4%). More receive threads on the one socket did not fix that.
- **Both ways at once at 1,200 does not fit through this machine's loopback, door or no
  door.** The control with no door and the same packet rate lost 61–71%. Both ways at 800
  through the door lost 0. Both ways at 1,200 needs the clients on another machine: **NOT
  RUN**.
- **Correction:** the "one receive thread tops out at 70,000–75,000 a second" in the first
  version of this page was wrong. The losses were in the kernel's loopback input queue, not
  in the door.

**Moving a player between servers:**
- **A saved character copied from one server's `players.db` to another's loads there**, at the
  old server's position. The control player got a new character instead.
- The front door can now re-route a client to another server (`route` on its control socket,
  tested).
- **A player crossed from one server to another with no disconnect (C2, `./layers.sh cross`,
  16:06Z):** the door ends RakNet and logs in on B while A saves the player. The row is copied
  live into B's `players.db`.
  - The client made 1 RakNet connect, got 0 kicks and kept online id 0. It was told nothing.
  - B loaded the character A saved.
  - **The player went 470 ms without a server update** across the switch. The no-switch
    control's longest gap was 511 ms.
  - The first try (14:58Z, 937 ms) moved the session but not the character.
- What is left for a region split is the Knox server and client mods' part (below). **Not
  built.**

Rerun:
```bash
./layers.sh 2 300
```
```bash
KNOX_LAYERS_DIRECT=1 ./layers.sh 2 300
```
```bash
KNOX_LAYERS_DIRECT=1 ./layers.sh 1 300
```
```bash
./layers.sh move
```
```bash
./layers.sh cross
```
```bash
KNOX_LAYERS_CROSS_SWITCH=0 ./layers.sh cross
```
```bash
target/release/examples/swarm --clients 1000 --pps 80
```
The polling door is the default now (`--poll-threads 2`). The 2 × 300 polling run passed it
explicitly (`KNOX_LAYERS_DOOR_ARGS="--poll-threads 2"`, the same thing). The thread-per-client
run is `KNOX_LAYERS_DOOR_ARGS="--poll-threads 0"`. Each `layers.sh` run takes the shared server
lock for its whole length: 2 × 300 takes about 7 minutes and needs about 18 GB.

## What it is

One UDP port in front of N stock 42.22.2 dedicated servers.
- **One upstream socket per client.** Each new client address gets its own UDP socket toward
  one backend. The backend sees one ordinary RakNet peer per client: the upstream socket's
  address. No datagram is read or changed, so the stock server needs no change.
- **The pick.** The backend with the fewest live clients (default), round robin, or a fixed one.
  The mapping is sticky. It is dropped after 60 s with no datagram from its client.
- **Threads, two modes for the way back.** std has no `poll` or `kqueue`, so without `unsafe`
  or a crate there are two ways to wait on many sockets:
  - **A thread per upstream socket** (`--poll-threads 0`, the first build): each blocks in
    `recv` (128 KiB stack).
  - **Polling** (`--poll-threads K`): K threads, each owning a share of the upstream sockets in
    non-blocking mode and reading all of them every `--poll-us` (default 1,000 µs).

  Either way there is one receive thread on the public port and one reaper. Since C1 the public
  port is read without blocking by default (`--in-poll-us 250`: emptied, then 250 µs of sleep).
  `--in-poll-us 0` is the blocking receive that the first 2 × 300 game runs below used. The
  drained receive ran once with game servers (the last row of the table below).
- **Re-route:** `--control 127.0.0.1:<port>`, `route <upstream-port> <backend>` (step 2 below).
- **Report.** Every 10 s: per backend, live and total clients, datagrams and bytes each way,
  errors.

The test (`cargo test -p knox-frontdoor`, one test, run in both modes, on loopback): two tagged
echo backends, four clients.
- A 1,400-byte datagram comes back intact both ways.
- The clients split A, B, A, B.
- 24 more datagrams stay on the same backends from the same upstream ports.
- `route` moves one client to the other backend through a new upstream port. The others stay
  put, and an unknown port is refused.
- After 300 ms of silence all four mappings are reaped and every upstream socket is closed (in
  the thread mode, every thread has ended too).
- A client that comes back gets a new upstream address.

## The runs

All on this machine (12 cores, 36 GiB), on 2026-11-29. Each server is the stock 42.22.2
`GameServer` with every Knox fix on, as in the 500-player run: walls 0, 0b, 0c, 0e, 0f, 4 and
0g, the hand-off, the 1,024-slot connection table and the bit-header pools. The pinned mod is
043ddd18 and the pinned agent 1450f4fe. Each server has a 12g heap; 2,400 warm-up ticks are
followed by 300 measured. The players are the r4 Rust load client's, in the town layout.
"Players" is the server's own count (`GameServer.getPlayerCount`) at its lowest over the
measured ticks.

| run (output in `<notes>/knox-server-runs/`) | server | players | world update median / p99 / max | late (> 110 ms) of 300 | front door |
|---|---|---:|---|---:|---|
| **1 × 300, no door** (the control; `layers-1x300-direct.txt`) | 1 | 300 | 39.6 / 70.8 / 162.7 ms | 1 | none |
| **2 × 300, no door** (one load client per server port; `layers-2x300-direct.txt`) | 1 | 300 | 48.2 / 72.7 / 218.0 ms | 2 | none |
| | 2 | 300 | 49.7 / 99.2 / 219.8 ms | 4 | |
| **2 × 300 through the door, a thread per upstream socket** (`layers-2x300.txt`) | 1 | 300 | 91.1 / 205.4 / 367.4 ms | **175** | 2.7 cores, 603 threads, 20.6 MB |
| | 2 | 300 | 91.6 / 214.5 / 477.6 ms | **152** | |
| **2 × 300 through the door, 2 polling threads** (`layers-2x300-poll2.txt`) | 1 | 300 | **59.1 / 103.0 / 116.3 ms** | **4** | **1.05 cores, 5 threads, 1.8 MB** |
| | 2 | 300 | **55.5 / 100.3 / 234.4 ms** | **5** | |
| **2 × 300 through the door, 2 polling threads, drained receive** (the default since C1; `layers-2x300-drained.txt`, 14:33–14:39Z; machine load 15.7 against 13.9 in the row above, so the difference is not separated from machine load) | 1 | 300 | 65.0 / 112.0 / 274.6 ms | 13 | 1.05 cores, 5 threads, 1.5 MB |
| | 2 | 300 | 60.5 / 116.1 / 293.7 ms | 9 | |

In both door runs:
- The door put 300 clients on each server (least live) and refused none.
- It made 0 send or receive errors.
- The load client had 600 of 600 in the world, 0 closed and 0 send errors.

In the polling run the door carried 15.5 M datagrams in (555 MB) and 15.7 M out (5.83 GB) in
360 s, about 43,000 a second each way.

How to read it:
- **Two servers can share this machine.** Without the door, 2 × 300 costs each server about
  9 ms of median against 1 × 300 (48–50 against 39.6 ms), and both hold 10 Hz.
- **The first door did not hold.** With a thread per upstream socket, the same 2 × 300 went to
  91 ms medians, and more than half the ticks were late. The players were all in and the door
  made no errors, but it took about 2.7 cores: 1,292 CPU-seconds in 476 s, about 37 µs a
  datagram. Each server tick sends to all its 300 clients at once, which wakes 300 door threads
  together, and they compete with the servers' own threads for the 12 cores.
- **The polling door holds 10 Hz.** Two threads read all 600 upstream sockets every
  millisecond: 1.05 cores (378 CPU-seconds in 359 s, about 12 µs a datagram), 5 threads,
  1.8 MB. Against no door it costs each server 7–9 ms of median and 1–2 more late ticks in 300.
  That is the price of the door's core on a machine the servers share. On its own cores or its
  own machine, it should cost the servers nothing. **Not run.**
- **The drained receive with game servers (one run, 14:33Z):**
  - VALID, 600 of 600, and the door used the same 1.05 cores.
  - The medians were 5–6 ms higher than the blocking run's (65.0 / 60.5 against 59.1 /
    55.5 ms), with 13 and 9 late ticks against 4 and 5.
  - The machine was busier: its 1-minute load averaged 15.7 against 13.9.
  - **Not separated from machine load:** with one run each, the busier machine and the receive
    mode cannot be told apart. A back-to-back pair would settle it: **NOT RUN** (queued last,
    after the crossing runs).
- **Heap stalls are not the cause.** Every allocation stall and the one `OutOfMemoryError`
  (in the 1 × 300 control) came after the results were written: in the shutdown, when every
  player leaves in the same second. 12g is tight for that mass leave. A real deployment should
  keep the 16g the one-server runs used, or players should leave in a staggered way.

## What the door costs, without a game server

`target/release/examples/swarm` (`<notes>/knox-server-runs/frontdoor-swarm.txt`, 09:43–09:46Z,
under the server lock):
- **Setup:** two echo backends and N client sockets, each sending 200-byte datagrams at a fixed
  rate. The round trip is measured straight to the backends, and then through the door,
  which runs as its own process so `ps` reads its CPU, memory and threads.
- **The rate:** 80 datagrams a second each way is what one load-client player exchanged with
  the real server in the 500-player run.

| clients × datagrams/s each way | way back | lost | added round trip p50 / p99 | door CPU | threads | RSS |
|---|---|---:|---|---:|---:|---:|
| 600 × 80 | a thread per socket | 0 | +1.6 / +3.1 ms | 1.67 cores | 603 | 22 MB |
| 600 × 80 | 2 polling threads | 0 | +2.0 / +1.9 ms | **1.16 cores** | **5** | **2.3 MB** |
| 1,000 × 40 | a thread per socket | 0 | +6.4 / +5.9 ms | 1.62 cores | 1,003 | 36 MB |
| 1,000 × 40 | 2 polling threads | 0 | +5.6 / +4.0 ms | 1.07 cores | 5 | 2.5 MB |
| 1,000 × 80 | a thread per socket | **38%** | +130 / +239 ms | 3.86 cores | 1,003 | 36 MB |
| 1,000 × 80 | 2 polling threads | **18%** | +110 / +118 ms | 2.20 cores | 5 | 2.5 MB |
| 1,000 × 80 | 4 polling threads | **20%** | +111 / +118 ms | 2.59 cores | 7 | 2.5 MB |

(The added round trip at 1,000 clients is mostly the swarm's own bursts: 1,000 datagrams leave
at the same instant and queue in the door.)

**1,000 clients:**
- **Fine at 40 datagrams a second each.**
- **Not at the real game rate of 80:** 18% lost in polling mode.
- **What this section first concluded was wrong.** It put the limit on the door's one receive
  thread, at 70,000–75,000 datagrams a second. The C1 runs below show the loss is in the
  kernel. Through a door on one machine every datagram crosses the loopback interface twice,
  and macOS's loopback input queue drops past about 250,000 packets a second here.

## C1: one door past 850 players

**Runs:** `target/release/examples/swarm`, 2026-11-29 13:48–14:10Z, under the server lock,
with no game server (`<notes>/knox-server-runs/frontdoor-c1.txt`).
- **Setup:** 1,200 clients and 3 test backends (400 each); 200-byte datagrams at 80 a second;
  10 s measured after 1 s of warm-up; machine load 4–7.
- **Two kernel counters, read from `netstat -s` around every run:**
  - "DLIL burst limit exceeded": loopback packets that the kernel's input queue dropped.
  - "dropped due to full socket buffers": packets that arrived at a socket whose reader had
    fallen behind.

**The swarm now has three modes:**
- **`both`:** echo, as before.
- **`up`:** clients send and the backends count.
- **`down`:** each backend sends 80 datagrams a second to each client, as a server tick does,
  and the clients count.

`--spread 1` sends each client at its own moment in the period, as independent players do.
Without it, all 200 clients of a worker send at once.

| what | runs | lost | kernel loopback drops | door CPU |
|---|---|---|---|---|
| **No door, 2,400 clients both ways** (the kernel control: the same loopback packets as 1,200 through a door) | 3 | **61–71%** | +0.67–1.13 M | none |
| Through the door, 1,200 both ways (blocking or drained receive, burst or spread) | 4 | **48–57%** | +0.06–0.62 M | 1.16–2.22 cores |
| Through the door, 800 both ways (spread) | 1 | 0 | +15 K | 1.58 cores |
| Through the door, 700 both ways (burst) | 1 | 0 | +11 K | 1.31 cores |
| **Client to server, 1,200, drained receive** (2 spread, 1 burst) | 3 | **0, 0, 0** | +26–28 K | **0.71–0.95 cores**; the receive thread 0.39–0.48 |
| Client to server, 1,200, blocking receive, 1 thread | 6 | 0 in 3 runs; 2.9%, 6.6% and 12.4% in the others | +21–61 K | 0.80–1.09 cores; the receive thread 0.47–0.58 |
| Client to server, 1,200, blocking receive, 2 threads / 4 threads | 1 / 2 | 5.1% / 0 and 5.5% | +31–84 K | 1.35–1.97 cores |
| Client to server, 1,500 (drained / blocking) | 1 / 2 | 27% / 33% and 39% | +0.39–0.53 M | 1.14–1.34 cores |
| **Server to client, 1,200** | 2 | **0, 0** | 0 | **1.30–1.38 cores** (2 pollers); one-way delay through the door p50 4.2 / 4.4 ms, p99 19 / 41 ms |

At 1,200 clients the door's memory was 2.5 MB in every mode, with 5 threads at one receive
thread. The drop counts include the warm-up second, when all 1,200 clients start at once. That
is why runs with 0 lost still show some.

What it shows:
- **The door itself dropped nothing:**
  - "Full socket buffers" stayed at 0 in every run, so no door socket ever overflowed.
  - The losses were dropped by the kernel's loopback input queue before they reached any
    socket. That counter rose along with the losses.
  - One exception: in the 1,200 both-ways run with drained backends, 492 K were lost and the
    counter rose only 61 K. That run is **not explained**.
- **This machine's loopback is the ceiling for tests on one machine.** It is near 250,000
  packets a second: both ways at 800 through a door is 256 K and passed; 1,200 is 384 K. A
  door doubles the loopback packets, so 1,200 both ways cannot pass here with any door. The
  no-door control at the same packet rate shows that.
- **The blocking receive is what lost on the way in at 1,200.**
  - Our reading, not verified in the kernel: a reader blocked on the socket has to be woken by
    the kernel's input thread for nearly every datagram. That slows the one kernel thread
    every loopback packet goes through.
  - Emptying the socket on a 250 µs timer instead (the new default, `--in-poll-us 250`) lost
    nothing in 3 runs and used less CPU. It adds up to 250 µs on the way in.
- **One receive thread is enough.** It used under half a core at 96,000 datagrams a second,
  about 4–5 µs each. More receive threads on the one socket cost more CPU and did not stop the
  loss. The costlier half is the way back: 2 pollers read all 1,200 sockets every millisecond,
  about 14 µs a datagram.
- **In a real deployment the players come over the network, not over loopback.** Loopback then
  carries only the door's traffic with servers on the same machine: 192 K packets a second at
  1,200 players. That is the same load as the one-way runs here, and both of those passed.
  This mix, with clients on another machine, is **NOT RUN**.

**What C1 still lacks:** 1,200 clients both ways at once with 0 lost. That needs a second
machine, for the clients or for the door and servers. **NOT RUN.**

Rerun (each takes the server lock for about 25 s):
```bash
target/release/examples/swarm --mode up --paths door --clients 1200 --backends 3 --spread 1
```
```bash
target/release/examples/swarm --mode down --paths door --clients 1200 --backends 3
```
```bash
target/release/examples/swarm --mode both --paths direct --clients 2400 --backends 3 --workers 8
```
The blocking receive, for the control: `KNOX_FRONTDOOR_ARGS=--in-poll-us,0`.

## Step 2: from layers to map regions

Layers are separate worlds: players on server 1 never see players on server 2. A map split
gives each server a region instead, and a player who walks over a border has to move from one
server to the next. That takes three things.

### 1. The Knox client mod reconnects through the front door

What the stock 42.22.2 client does (`javap -c`):
- `GameClient.startClient()` builds its `UdpEngine` (the RakNet peer and its UDP socket) only the
  first time. On every later connect in the same game session it calls
  `udpEngine.Connect(ip, port, password, steamRelay)` on that same engine.
- So a reconnect leaves from the **same client UDP port**. Through the front door that matters:
  the door's mapping is keyed by the client's address, so a plain reconnect would land on the
  same server again.
- Lua exposes `disconnect()`, `forceDisconnect()` and `serverConnect(...)` (11 arguments) in
  `LuaManager.GlobalObject`. The client mod can drop the connection and connect again to the
  same front door address with these.

What the player sees: the stock client drops its loaded world on disconnect and shows its
connect and loading screens again on connect. Whether it can keep its chunks across a reconnect
was **not checked**. A seamless crossing (no loading screen) would need the client to swap
connections under a running game, a much bigger client change, not designed here.

### 2. The front door routes the reconnect to the region's server

**Built (in the crate, not yet run against game servers):** a control socket on the door,
`--control 127.0.0.1:<port>`, with the command `route <upstream-port> <backend>`.
- A server knows each client only by the door's upstream address it sees (`127.0.0.1:<port>`).
  The door knows which client is behind each upstream port.
- `route` closes that client's mapping and pins the client to the new backend. The client's next
  datagram from the same address (the reconnect's first RakNet handshake packet) opens a new
  upstream socket toward the new server.
- The forwarding test covers it: the routed client reaches the other backend through a new
  upstream port, the other clients stay put, and an unknown port is refused.

The order a crossing would use:
1. Server A (a Knox server mod) sees player P cross the border.
2. A saves P and hands P's character to server B (part 3).
3. A sends `route <P's upstream port> <B>` to the door, and then tells P's client to reconnect.
4. The client mod disconnects and connects to the same door address. The door sends it to B,
   and B loads P where A left them.

Datagrams of the old connection still in flight after step 3 reach B as packets from an unknown
peer. RakNet ignores those and the client's handshake retries, but this was **not run**. A pin
whose client never comes back stays in the door's table (it is small; a timeout for it is not
built).

The alternative without a door command is one door port per region (for example 27601 + r,
`--rule fixed:r`), with the client mod reconnecting to its region's port. It costs nothing in
the door, but every region's port is then public.

### 3. The character moves from one server's player database to the next

Where the server keeps a character (`javap -c zombie.savefile.ServerPlayerDB`):
- One SQLite file per server save, `players.db`, table `networkPlayers` with columns `id, world,
  username, steamid, playerIndex, name, x, y, z, worldversion, isDead, splitUsername, data`.
- At login the server loads by `username` (by `steamid` in Steam mode), `world` and
  `playerIndex`. `world` is `Core.gameSaveWorld`, the server's name, so a copied row must get
  the new server's name there.
- `data` is the character as `IsoPlayer.save` wrote it. The server reads it back with
  `IsoPlayer.load(buffer, worldversion)`. A row marked dead is deleted at load.

**The copy test (`./layers.sh move`, 09:56–10:02Z, `<notes>/knox-server-runs/layers-move.txt`):
LOADED.** Two fresh stock servers, A (`knoxmove1`) and B (`knoxmove2`), every fix on.
1. **On A:** load-client player Mover1 logged in, got a new character at (11182, 6860, 0) and
   walked for 60 s. A's row was then `Mover1 | x 11191.87 | y 6838.41 | z 0 | worldversion 251 |
   isDead 0`, with a 3,370-byte `data` blob.
2. **The copy:** both servers stopped, and the row was copied into B's `players.db` with `world`
   set to `knoxmove2` (one `INSERT ... SELECT` through `sqlite3`).
3. **On B, restarted on its own saved world:**
   - Mover1 logged in, and B's profile reply said the character exists at (11191, 6838, 0):
     A's last position, and no new character was made.
   - The control Mover2, never on A, got a new character (at 8471, 11891, 1).
   - B logged no "cannot load player data". Its only two exception lines are the world-generation
     `WindowShape` lookup every run logs.
4. **After B saved:** Mover1's blob was still 3,370 bytes, with 5 bytes changed (B did write
   it back).

What it does not show:
- **Inventory, skills and health were not compared field by field.** The blob came back
  99.85% equal, but which 5 bytes changed was not decoded.
- **A did not stop cleanly.** It was still up 180 s after `quit`, with its one player gone, and
  was killed. Its `players.db` already had Mover1's walked-to position, so the copy is good, but
  why A hung in shutdown was not looked into.

What else belongs to a player on one server, and would have to move with them or be shared
(none of it checked):
- **The account:** the server's `db/<server>.db`. With `Open=true` the new server makes the
  account at first login. With a whitelist it has to be copied too, and access levels with it.
- **Safehouses and factions** are per server.
- **A vehicle being driven, and animals being carried.**
- **Item IDs:** whether they stay unique across servers was not checked.

**A live move.** The copy test above copied the row with both servers stopped. A live move would
have A's Knox mod hand the row to B's Knox mod over a local socket, and B write it with its own
`ServerPlayerDB` connection (one writer per SQLite file) before the client arrives. B's own
login path then loads it. **NOT RUN.**

### The world at the border

Each region server has the whole map, but it simulates and saves only the parts its own players
load. A player standing on A near the border sees B's side as A's copy of it: not looted where
B's players looted, no structures B's players built. Zombies chasing a player do not follow
across. Three ways out, cheapest first:
1. **Borders where little happens:** zone lines on the roads between towns. The crossing is a
   short trip with a loading screen, like the zone lines of early MMOs.
2. **Overlap strips** that both servers simulate. This means two authorities over one strip:
   hard.
3. **Shared world state:** the Knox simulation owning zombies and world state for every region
   (docs/MMO.md, step 2). That is the long road.

### C2: a crossing with no disconnect (design)

**Why the door must change.** The reconnect above shows a loading screen. Today's door cannot
do better: it is a NAT relay, so the client's RakNet session runs end to end with server A, and
a RakNet session cannot be handed to another server. Each end holds per-session state that B's
native RakNet lacks:
- both GUIDs;
- the u24 datagram numbers each way, and the ACK/NAK ranges that name them;
- the u24 reliable message numbers;
- the ordering index of channel 0 (every PZ packet goes reliable-ordered on channel 0);
- split-packet ids.

**What the door must do at a border:**
1. **End RakNet itself.** One session runs client to door for as long as the player is in the
   game, and the door runs its own session with each server. It copies PZ packets
   (`0x86 | u16 type | body`) between them and does its own acks and resends on each side.
   - The first build does this from the client's first datagram.
   - Later, only players near a border need it. Taking over a relayed session mid-stream is
     possible, since this RakNet runs without security and the door can follow both sides'
     numbers, but it is more work.
2. **Log in on B before the switch.** A's Knox mod saves the player and hands the row to B.
   The door then opens a session to B and logs in as the player:
   - It replays the client's own packets from `Login` through `PlayerConnect`. 42.22.2 sends
     the account password in clear in `Login` (`~/knox-loadclient/notes/PROTOCOL.md`).
   - It keeps to itself B's replies the client already has: the profile, the world-load
     parts, `RequestData` and `SpawnRegion`.
3. **Switch.** On B's `ConnectedPlayer` reply, the client's packets go to B. A's session closes
   once its last reliable data is acked, and anything A still sends is dropped.

**IDs at the switch:**
- **The player's own onlineId (i16) would change.**
  - It is `slot × 4 + playerIndex`, where the slot is the server's first free one
    (`GameServer.receiveClientConnect` → `getFreeSlot`), so B gives another.
  - It appears in many packets both ways: PlayerUpdate, Teleport, ExtraInfo,
    AddItemInInventory, zombie targets, hits.
  - Proposed: rewrite nothing. B's Knox mod makes B pick the player's slot from A (a redirect
    on `getFreeSlot`, fed from a slot table the door keeps for all its servers). The door
    refuses the switch if B's reply carries another id.
  - One player on two fresh servers gets slot 0 on both, so the first test needs no redirect.
- **Other players, zombies and vehicles are not remapped but cleared.** Their ids are per
  server and collide, since both servers count from 0. At the switch the client must drop all
  of A's remote entities and its zombie ownership (`ZombieList`), and B sends its own as to any
  newcomer. The Knox client mod does that on a message from the door, which knows the instant.
- **Item ids travel inside the saved character.** `InventoryItem.save` writes the id and
  `load` reads it back, so the inventory keeps A's ids on B. Whether B could give one of those
  ids to another item: **NOT CHECKED**.
- **B's per-connection state starts empty:** its chunk table (`ClientServerMap`) and the
  relevant range. The client already holds the chunks, though B's copy of the border can
  differ from A's ("The world at the border").
- **Game time and weather come from each server.** Region servers must keep them in step, or
  the client sees a jump.

**The cost:** for a player it terminates, the door decodes, acks and re-sends every datagram
instead of copying it.

**The measure (with the load client's border walk, D3):** the longest gap in server-to-client
game packets at the client across the crossing. The client must see no RakNet disconnect and no
new handshake.

**The smallest first build:**
- One load-client player and two fresh stock servers, both of which give it slot 0.
- The door ending RakNet for that player, and the row copied live.

**Built (14:35Z): the door's terminate mode.** It sits behind the cargo feature `terminate`, so
default builds stay std only, and is started with `--terminate`.
- **RakNet:** the load client's (`knox_loadclient::raknet`), used by path, by the conductor's
  decision; only rust-load-client edits it.
  - Toward the client: its `MockRakServer`. A production server side, `raknet::server`, is
    asked of rust-load-client.
  - Toward each server: a `RakClient` per player.
- **What it forwards:** every message, in the class and channel it came in (16:18Z). The client
  side is now the load client's production `raknet::server`, and the server side uses
  `on_udp_meta`. Until 16:18Z, everything was re-sent ReliableOrdered on channel 0, including
  the UnreliableSequenced player updates; the 16:06Z crossing ran that way.
- **The switch:**
  - The door records the client's Login, LoginQueueDone, LoadPlayerProfile, CreatePlayer and
    PlayerConnect.
  - On `switch` it replays them to the new server: Login with LoginQueueRequest, then
    LoginQueueDone and LoadPlayerProfile on ConnectionImmediate, then PlayerConnect, or
    CreatePlayer if that server has no character.
  - It keeps that server's replies to itself until the ConnectedPlayer reply, and refuses the
    switch if that carries another online id.
  - Then it moves the client's traffic and closes the old session.
- **Commands:** `detach` closes the player's server session, so the server saves the player.
  `players` and `reset-gaps` cover the measurement.
- **The gap:** measured at the door, from server-to-client packets per player.
- **What it is still missing:**
  - The other players stay relayed only if they never cross: today `--terminate` ends RakNet
    for every client.
  - Its cost per player against the relay is **not measured**.

**Offline check (14:30Z, no game server):** two of the load client's `mock-server`s behind the
terminating door, one unchanged r4 load-client player, and `switch Knox1 1` at 23 s (two runs).
- The door logged in on B in 16–17 ms, kept back B's 5 login packets and closed A's session.
- The player stayed in the world to the end of its run: 1 RakNet connect, 0 resends, and its
  only close "stopped at end of run".
- B had it in the world with 0 errors and no speed jump.
- The gap number means little on the mock, which only answers the client: it goes quiet for up
  to 4.5 s with no switch too.

**On real servers:** `./layers.sh cross`, with `KNOX_LAYERS_CROSS_SWITCH=0` as the control.
1. Two fresh servers with the same `SpawnPoint`, and the player walking a line on A.
2. Gaps reset 20 s after it is in the world.
3. After 40 s more: `detach` (A saves the player), the row copied into B's `players.db` with B's
   world name, then `switch`.
4. The client runs on for 60 s.

The judge is CROSSED when all of these hold:
- the door's side: 1 switch, and its switch line says "the character was already there" (B
  answered LoadPlayerProfile with the copied character, so no CreatePlayer was sent);
- the client's side: 1 RakNet connect, no kick, in the world to the end, the same online id;
- B's side: exactly 1 "Connected new client" line in its log (the stock log names no username),
  and B's saved row moving on from where it was copied in.

The control must give STAYED, with no join on B. sqlite3 runs with a 5 s busy timeout. Each run's
logs (both servers, the door, the events, the client) are kept in `sandbox/layers/keep-<tag>-<time>/`,
because the next run reuses the folders.

**First run on real servers (14:58Z; control 15:02Z): NOT CROSSED.**

| | switch run | control (no switch) |
|---|---|---|
| RakNet connects / kicks | 1 / 0 | 1 / 0 |
| client in the world to the end | yes | yes |
| online id before / after | 0 / 0 | 0 / 0 |
| longest server-to-client gap after the reset, measured at the door | **937 ms**, across the switch | 505–512 ms |
| B's login, run by the door | 159 ms; 155 of B's packets kept back | – |
| client packets dropped while detached | 8 | 0 |
| the character on B | **a new one** | – |

- **No disconnect:** the client was told nothing. It got no new ids and no reload.
- **The character did not move.** The copy into B's `players.db` failed with `database is
  locked`, so B made a new character from the client's CreatePlayer.
  - The cause, from `javap -c zombie.savefile.ServerPlayerDB`: `create()` reads
    `getMetaData().getColumns(…)` with autocommit off and never commits. From startup, B holds a
    SQLite SHARED lock until it first saves a player.
  - `serverLoadNetworkCharacter(int, String)` does the same after every login.
  - The fix is asked of knox-server: commit on `ServerPlayerDB.conn` after those two methods,
    behind a flag that only the cross mode sets.
- **The judge:** the first run's judge looked for the username in B's log, which the stock log
  never has. The control overwrote B's log from the switch run. Both are fixed as above; B's side
  of that run is lost.
- **NOT RUN:** the rerun with the fix.

**Where the 937 ms went (debug view, 15:40Z).** The view is redrawn from the report's numbers,
because that run kept no per-packet trace:
- **778 ms between A's last message and the switch command.** In that time the door detached,
  the harness waited for A's save (polled every 100 ms; seen after 400 ms), the row copy failed,
  and the harness sent `switch`.
- **159 ms for the door's login on B.**

So most of the gap is the harness's hand-off, not the door.

**The overlap is built (15:50Z): `prepare` and `go`.**
- `prepare <player> <backend>` logs in on B with the client's own packets, as far as B's answer
  to the login queue. The door then holds LoginQueueDone and LoadPlayerProfile, because B reads
  the row only after them.
- `go <player>` releases them, and the switch follows at B's ConnectedPlayer.
- So B's RakNet connect, Login and queue run while A saves. After the copy, only the
  profile-to-ConnectedPlayer steps are left.

The harness's hand-off is now one process (`crates/knox-frontdoor/tools/cross-handoff.py`):
`prepare`, `detach`, A's row read every 10 ms until A has saved, the row copied in one
transaction, `go`. The old way was a shell loop of `sqlite3` and Python processes, polling every
100 ms. `KNOX_LAYERS_CROSS_OVERLAP=0` gives the serial order with the same helper.

**Offline (mock servers, 15:49Z):**
- B's login reached the hold 6 ms after `prepare`.
- `go` came 331 ms after the detach: a 300 ms sleep standing in for A's save and the row copy.
- The switch followed 8 ms after `go`.
- A second player, prepared and released without a detach, moved straight from A to B with a
  180 ms gap across the switch.
- Each client: 1 connect, to the end of its run.
- View: `views/frontdoor-prepare-go-offline-mock-1549Z.png`.

**CROSSED on real servers (16:06Z, `./layers.sh cross`, overlap, knox-ferric 95e14f8d with
`KNOX_FERRIC_PLAYERDB_COMMIT=1`).** One load-client player moved from A to B with no disconnect.
The player went **470 ms without a server update** across the switch.

| | switch run | control (no switch) |
|---|---|---|
| RakNet connects / kicks | 1 / 0 | 1 / 0 |
| online id before / after | 0 / 0 | 0 / 0 |
| in the world to the end | yes | yes |
| gap across the switch | **470 ms** | – |
| longest gap in the run | 517 ms (before the switch) | 511 ms |
| the character on B | the one A saved (no CreatePlayer); B saved it on from there | – |

- **The client was told nothing:** no ids and no reload. The switch sits inside the server's
  normal worst silence.
- **The 470 ms, from the trace:**
  - A's own silence before the detach: 219 ms.
  - B's login up to the hold: 46 ms, run alongside A's save. A saved 80 ms after the detach.
  - The harness's lock probe: 68 ms (it leaves the critical path next).
  - The copy: 0.5 ms.
  - From `go` to the switch: 101 ms (B loading the player).
- **Serial order, from the same trace:** about 516 ms. The overlap saves only B's 46 ms
  pre-hold login.
- **Why 15:53Z was NOT CROSSED (6,240 ms):** the copy ATTACHed A's file inside BEGIN IMMEDIATE,
  which wants a write lock on A too. A holds an open read right after its save (the probe shows
  it), so the copy timed out after 5 s, and B made a new character. The copy now reads A on its
  own connection.
- **Views:**
  - `views/frontdoor-crossing-overlap-1609Z.png`;
  - `views/frontdoor-crossing-overlap-control-1615Z.png`;
  - `views/frontdoor-crossing-locked-1557Z.png` (the failed one).

**CROSSED again with the door on `raknet::server`, each message's class kept (16:24Z).**
- The gap across the switch was **593 ms**. The control STAYED, with a longest gap of 514 ms.
- Client: 1 RakNet connect, 0 kicks, online id 0 → 0. B loaded the character A saved.
- **The 593 ms:**
  - A's silence before the detach: 38 ms.
  - B's login up to the hold: 50 ms, overlapped.
  - Held for A's save: 406 ms. A saved 452 ms after the detach.
  - From `go` to the switch: 99 ms.
- **A's save time is now the biggest piece:** 80, 312 and 452 ms in three runs. A's save thread
  (`ServerPlayersVehicles$SPVThread.run`) calls `ServerPlayerDB.process()` and then
  `Thread.sleep(500)`, so a departing player waits 0–500 ms for the next pass.
  - Asked of knox-server, subject to the conductor: a knox-ferric redirect of that sleep, to
    about 20 ms or woken when a save is queued. Expected gap: about 150–170 ms.
- **`detach-next <player>`** (`KNOX_LAYERS_CROSS_DETACH_NEXT`, on by default from 17:25Z by the
  conductor's decision 11): the door detaches right after A's next message to the client, so the
  gap starts fresh. Built and tested offline (the 1 s timeout path, again at 17:24Z on the build
  against load-client r8). A load-client run with and without it, to measure the gain, is still
  NOT RUN.
- **The real client (decision 10):** `KNOX_LAYERS_CROSS_CLIENT=external ./layers.sh cross`.
  - No load client. The door comes up and waits for the conductor's own game client to join as
    `knoxac`.
  - The hand-off runs 60 s after the client is in the world, which is A's ConnectedPlayer.
  - The run ends when the client leaves.
  - The judge is the door's half: 1 session with the door, the same online id, B loaded the
    character A saved, and the client left on its own.
  - The client's half is the conductor's: its log, a view dump each second, window captures and
    the client judge.
- **The lock probe** now runs after `go`, off the critical path.
- **Views:**
  - `views/frontdoor-crossing-rakserver-1624Z.png`;
  - `views/frontdoor-crossing-rakserver-control-1629Z.png`.
- **NOT RUN:** the save wake, `detach-next` with a load client, a border line the door watches
  in the client's position messages.

### The first real-client crossing (17:29Z)

**What ran:** the conductor's game client joined A through the door as `knoxac`. 60 s after A's
ConnectedPlayer the door ran prepare, then `detach-next` (42 ms later, right after A's next
message), the copy and go.

**Door side: CROSSED.**
- B already had the character, and the online id stayed 0. There was 1 session with the door.
- After the switch, 175 messages went up to B and 4,486 came down from B. The client left on its
  own 46 s later.
- B's players.db commits: load_ok=1, failed=0.

**Client side (the conductor):** no connection-lost screen, no second login, no freeze. But 1,364
exceptions in the 1.2 s after the switch.

**The gap: 10,221 ms, from a harness bug.**
- `cross-handoff.py` waited for A's row to change position. The player stood at the spawn, so the
  wait ran into its 10 s timeout, although A had written players.db within the second.
- Fixed: it now waits for A's commit (`PRAGMA data_version`), capped at 2 s. Note that a commit
  that rewrites identical bytes changes nothing and shows nothing.
- The rest of the gap: detach 8 ms; go to switch 213 ms (99 ms with the load client).
- B's first world update came 691 ms after its ConnectedPlayer. The load-client runs show 450–510
  ms there.

**The client's errors: two separately generated worlds.**
- **Global objects:** B sent 681 GlobalObjects (`NewLuaObjectAt`) after the switch. These are
  the same 681 that A sent when the client first loaded the area, so the client already had them.
  - The stock server makes a global object and sends it as new only when it first loads a square
    that has none in its store (`media/lua/server/Map/SGlobalObjectSystem.lua`,
    `loadIsoObject`).
  - A joining client gets the existing ones in its initial state
    (`SGlobalObjects.saveInitialStateForClient`), which the door does not replay on B.
- **Vehicles:** B's 13 VehicleUpdate named its own vehicles, under ids that the client held as A's
  vehicles. The result was an NPE in `VehiclePartModels.parse` and a failed
  `VehicleAuthorization`.
- **Fix, built, NOT RUN:** `KNOX_LAYERS_CROSS_WORLD=shared`, the new default.
  - A generates the spawn area with a load-client player standing 40 s, quits and saves. Its save
    is copied to B, and both start from it.
  - This is the region cluster's shape: one world, split by area.
  - What changes after the copy (zombies, dropped items) still differs between the two servers.
    That belongs to the border step: who owns a chunk.
  - The report counts B's GlobalObjects and VehicleUpdate in the 5 s after the switch.
- **View:** `views/frontdoor-crossing-real-1729Z.png`.

### Real-client rerun 2 (17:52Z): one world, the harness fix, no save wake

**Door side: CROSSED, 348 ms across the switch.**
- B already had the character, and the online id stayed 0. There was 1 session with the door, and
  the client left on its own 57 s after the hand-off.
- **The 348 ms:** 20 ms from the detach; 220 ms held for A's save, which came 236 ms after the
  detach (the stock 0–500 ms sleep); 108 ms from go to the switch.
- The door dropped 1 client message while detached, a 42-byte PlayerUpdateReliable. Run 1 dropped
  58.

**B in the 5 s after the switch:** 194 GlobalObjects and 24 VehicleUpdate. Run 1: 685 and 13.
- A sent the same 194 as new at 62 s, while the client's character was being made. They are
  squares that the single standing warm-up client (13×13 chunks, about ±52 tiles) had not loaded.
- **Fix, built, NOT RUN on servers:** the warm-up is now 9 load clients (r9 `--at`, speed 8) on a
  3×3 grid 100 tiles apart, about ±150 tiles. It was checked offline against the mock server: all
  9 reached the world.

### Real-client rerun 3 (18:05Z): the 3×3 warm-up, the save wake, vehicle and zombie ids traced

**Door side: CROSSED, 419 ms across the switch.**
- B already had the character, and the online id stayed 0. There was 1 session with the door, and
  0 client messages were dropped.

**The save wake works.** A committed 36 ms after the detach (rerun 2: 236 ms). knox-ferric's
counters on A: 2 adds, 2 woken, 0 stock sleeps.

**B in the 5 s after the switch:** 3 GlobalObjects (rerun 2: 194) and 24 VehicleUpdate.

**Vehicles:** the same 6 vehicles had the same network ids on A and B (245–255), at the same
positions. In one world, both servers load them in the same order, so the conductor's decision 18
(remove A's vehicles at the switch) waits for evidence that the ids differ.

**Zombies:** the same 17 zombies were sent under different ids, 3994–4010 on A and 6451–6467 on B.
- The client keeps A's 17 while B's arrive.
- The stock `ZombieDeleteOnClient` (id 50) could drop A's at the switch. That is the conductor's
  call, since knox-server is replacing stock zombies.

**Why the gap rose:**
- 40 ms from the detach to go, then 379 ms from go to the switch.
- Of that, 361 ms is B handling PlayerConnect (91 ms in rerun 2). B was idle until then and had a
  larger save (15 MB and 11 vehicles, against 7.7 MB and 3).
- Not yet proven to be area loading. `KNOX_LAYERS_CROSS_KEEPERS=1` puts a load-client player at
  the spawn on both A and B, so B already holds the area. Both join first, so the crossing player
  has the same slot on both servers.

**View:** `views/frontdoor-crossing-real3-1805Z.png`.

**The real client's side of rerun 3 (the conductor's report):** 0 exceptions in the whole run
(1,364 in run 1, 380 in rerun 2). The one trace of the switch was three slow ticks at 18:05:05–07Z
(up to 1,294 ms, where the median is 1,000). In its first 3 s after the switch, B sent 1,560
messages and 301 KB, mostly ObjectModData and ObjectChange. A sent 44 messages and 7 KB in a 3 s
window before.

### Load-client crossings, B cold and B warm (18:15–18:33Z, decision 22)

Setup: one world from the 3×3 warm-up, save wake on, the mover circling the spawn
(`KNOX_LAYERS_CROSS_MOVER_PATH="circle --radius 12"`).

| B | detach-next | gap across the switch | A's save after the detach | go to switch |
|---|---|---|---|---|
| cold | on | 163 ms | 36 ms | 124 ms |
| warm (`KEEPERS=1`) | on | 61 ms | 43 ms (detach to go) | 18 ms |
| warm | off | 83 ms (25 ms of it A's silence before the detach) | 38 ms | 17 ms |

- **All three crossed:**
  - 1 RakNet connect, no kick, and the mover ran to the end.
  - The online id was the same before and after: 0 cold, 4 with keepers.
  - B had the character, and the mover moved on.
  - B sent 0 GlobalObjects after the switch.
- **The judge bug:** the two warm runs printed NOT CROSSED only because the judge wanted 1 join on
  B, and B's keeper made 2. Fixed (`B_JOINS_WANT`); those views were redrawn with the corrected
  verdict.
- **For a cluster:** B's PlayerConnect costs 124 ms when B is cold and 18 ms when it is warm. So B
  must hold its border area, or load it on prepare (knox-server, the border design).
- **detach-next** saved 22 ms in this pair (one sample each).
- **The zombie forget** (`--switch-forget-zombies`; `KNOX_LAYERS_CROSS_FORGET_ZOMBIES=1`) was
  checked offline: 8 messages, 65,576 B, both load clients ran to the end. NOT RUN on real
  servers.
- **Zombies in view:** `KNOX_LAYERS_CROSS_HORDE=N` (A's console runs `createhorde N Warm5` before
  the copy).
- **Views:** `views/frontdoor-crossing-load-{cold,warm,warm-nodn}-1830Z.png`.

### Real-client zombie joins (18:39–18:46Z, the conductor's choice 1 under decision 22)

**Setup:** two joins from the same save.
- 6 zombies were spawned by A's console (`createhorde2 -count 6 -radius 2 -x 7411 -y 6017`), 15
  tiles east of the spawn, 2 s before the warm-up's players left.
- The world was kept (`KNOX_LAYERS_CROSS_WORLD_KEEP` / `_FROM`).
- Save wake on, detach-next on, keepers off.

| join | zombie forget | switch (UTC) | gap | go to switch | dropped | horde zombie id, A -> B |
|---|---|---|---|---|---|---|
| 1 (control) | off | 18:41:02 | 179 ms | 141 ms | 0 | 11774 -> 4634 |
| 2 | on | 18:44:54.6 | 184 ms | 146 ms | 1 | 24123 -> 19126 |

- Both CROSSED on the door's side.
- **The forget in join 2:** 8 ZombieDeleteOnClient messages (65,576 B), sent within 62 µs at the
  switch and 0.1 ms before B's first message.
- **The client's side** (the conductor's 2 s captures, client build 7db3aae70357dedf, 0 exceptions
  in both): before each switch, one horde zombie stood at the kitchen's east door, outside the
  glass.
  - **Join 1 (control):** the zombie stood on 4 s after the switch and was gone 6 s after. That
    fits the client's 5 s rule for a zombie with no update.
  - **Join 2:** gone in the first frame after the switch, 0.7 s.
  - So the forget removes the lingering copy. No double was seen in either join: B's copy was back
    at the horde point, out of view.
- **Exact switch times:** from the hand-off's vars file mtime and the door's µs trace. Join 1 was
  18:41:02.0-02.1Z. Join 2 was 18:44:54.32Z (my earlier 54.6 was an estimate).
- **Why the zombie stood on**, by the traffic, with packet ids from javap ordinals of `PacketTypes$PacketType`:
  - The client owned A's zombies. A's ZombieList(45) named 24 ids every ~3 s, and the client sent
    ZombieSimulation(46) and ZombieHitThumpable(163) up for them. A's last ZombieSynchronization
    to the client came 59 s before the switch.
  - B's first ZombieList, at +11 to +12 ms, had 0 ids. Ownership then grew to B's own 24 within
    about 1 s.
  - B's first zombie sync came at +470 ms (join 1) and +526 ms (join 2), with its copies at the
    horde point (7411.4,6016.6).
- **Join 2's one dropped message** was the client's VehicleRequest for vehicle 5, 85 ms before the
  switch, while it had no server.
- **One of A's zombie messages reached B.** 32 ms after the switch, the client's Thump for A's
  zombie 24127 (Door) reached B. B logged "not consistent" and dropped it.
- **B's log has nothing from the deletes.** They go from the door to the client only. After the
  connect, B logged the same 7 ActionSystem and 7 Ragdoll warnings in both joins.
- **B's copies arrived:** the client started sending ZombieHitThumpable for them from +36.7 s
  (join 1) and +21.5 s (join 2).
- **Left for the border design:** a zombie's position lives on one server, so the zombie at the
  door is lost either way. The options are stock zombies handed over, or Knox's own zombies with
  cluster-wide ids and positions.
- **View:** `views/frontdoor-zombie-forget-compare-1854Z.png`, drawn by
  `crates/knox-frontdoor/tools/zombie-join-view.py`.
- **A cold B with the real client** took about 140 ms from go to the switch in both joins, not
  rerun 3's 361 ms.

**View:** `views/frontdoor-crossing-real2-1752Z.png`.

The door now writes `--trace` (one line per message each way, login step, command and switch).
`layers.sh cross` passes it and draws the run with `crates/knox-frontdoor/tools/door-view.py`, so
the rerun's view is per message. The views:
- `views/frontdoor-crossing-1458Z.png`;
- `views/frontdoor-crossing-control-1503Z.png`;
- the tool checked offline on mock servers: the login on B in 17 ms, each step about 2.5 ms
  apart.

The views are in the conductor's notes folder.

### The walkable border, step 2 with the load client (19:36–21:56Z, decision 26): BORDER PASSED in run 5

The design is `docs/BORDER.md`. The door crosses players itself, from their own PlayerUpdates.
The hand-off helper serves every crossing: `tools/cross-handoff.py --serve`. The judge and view
are `tools/border-judge.py`.

**Setup** (the same for each main run): the kept world `sandbox/layers/world-border`, line
x = 7400, prepare 6, cancel 10, hysteresis 3, dwell 2 s, keep-both (the test arrangement for
slots), keepers on, save wake on, forget zombies on. 24 walkers on radius-24 circles through the
spawn at 6 tiles/s, 12 pacers on 6-tile lines, the border on for 180 s.

| run (keep dir) | crossings started | switched | failed | online-id refusals | gap p50 / p90 | end rows ok | server saves lost |
|---|---|---|---|---|---|---|---|
| 2 (`keep-cross-border-main-20261129T194007Z`) | 86 | 39 | 47 | 22 | 59 / 5,073 ms | 33 of 36 | 12 |
| 3 (`keep-cross-border-main-20261129T195103Z`) | 50 | 28 | 22 | **0** | **51 / 101 ms** | **36 of 36** | 1 |

| 4 (`keep-cross-border-main-20261129T215000Z`) | 336 | 336 | 0 | 0 | 43 / 52 ms | NOT CHECKED | 0 |
| **5** (`keep-cross-border-main-20261129T215703Z`) | **336** | **336** | **0** | **0** | **45 / 55 ms** | **36 of 36** | **0** |

Every run had 0 kicks, 1 RakNet connect per client and 0 pacer crossings. Every failure ended
with the player back on the server it left. Messages kept for the next server: 2,148 in run 2,
1,187 in run 3, 34 in run 4 and 47 in run 5.

**Runs 4 and 5 (21:46Z and 21:53Z) are the design as written, on knox-server's pin `05d5333a`.**
- **What changed from run 3:** each server gives a player the slot the door names
  (`KNOX_FERRIC_DOOR_SLOT`, BORDER.md open 1), so there is no held-login arrangement
  (`KNOX_LAYERS_BORDER_KEEP_BOTH=0`). The prepare and cancel bands are on, and crossings go in
  any order. The pin also has the commit after each save, and the helper's copy is the
  `BEGIN EXCLUSIVE` tries.
- **Run 5 is BORDER PASSED:**
  - 336 of 336 crossings switched. 23 of 24 walkers crossed 14 to 16 times each; the 24th
    circle does not reach 3 tiles past the line.
  - The gap across the switch, all 336: min 28, p50 45, p90 55, p99 108, max 153 ms.
  - Slots: every login of a door player got the slot the door named (A 326 of 326, B 317 of 317).
  - Row copies: 336, 1 try at p50 and 2 at most, waiting 13 ms at most.
  - The save-commit hook ran 249 times on A and 176 on B with 0 failed.
  - End rows: 36 of 36 within 3 tiles of the last position.
- **Run 4 had the same crossings, and its end rows are NOT CHECKED.** `layers.sh` stopped at its
  `~/Zomboid` guard, and its exit cleanup removed both players.db files.
  - The write was the conductor's `verify/realgame.sh`, staging its files under the real
    `~/Zomboid` at 21:47:12Z. The conductor fixed its marker.
  - The guard now runs after the files are kept. It passes a change only when no changed path
    carries the run's names and the real client's marker or script accounts for it.
- **Two silent stops before run 4** (20:44Z and 21:22Z) were a harness bug: with keep-both off,
  the assignment that builds the door's arguments ended in a failed test, and `set -e` ended the
  script with no message.
- **The door's own cost in run 5's 180 s window** (the door measures it, `latency` on the control
  socket):
  - CPU: 27.3 s for 36 players, which is 15% of a core, 0.42% a player.
  - Delay client to server: p50 ≤ 0.1 ms, p90 ≤ 0.55 ms, p99 ≤ 14 ms, max 57 ms.
  - Delay server to client, an upper bound per pass: p50 ≤ 1.3 ms, p99 ≤ 2.5 ms, max 90 ms.
- **View:** `views/frontdoor-border-main5-2153Z.png` (run 4: `frontdoor-border-main4-2146Z.png`).

**Run 2's causes and their fixes:**
- **The door's control socket answered one command at a time.** `detach-next` replies queued up
  to 5.5 s (p90 3.9 s), and crossings timed out after A had let go. Fix: one thread per command.
  Run 3 had 0 online-id refusals.
- **0 ms gaps** came from A's messages that were relayed after a mid-batch detach. Fix: the gap is
  measured only while the player has a server.
- **"database is locked":** the copy was one write with a 5 s busy wait.
  - While waiting it held RESERVED and then PENDING, which stops new reads.
  - A server that already holds a read gets SQLITE_BUSY at once when it saves: 12 saves were
    lost (`serverUpdateNetworkCharacterInt`).
  - Fix: the copy is `BEGIN EXCLUSIVE` tries with no busy wait, every 10 ms for 8 s, one copy
    per file at a time.
  - Run 3, still with IMMEDIATE tries, lost 1 save. EXCLUSIVE tries lose 0 in the emulation below
    and are not yet run in a server.

**Run 3's remaining cause: a server's save leaves a read open on its players.db.**
- **The order in the save:** `serverUpdateNetworkCharacterInt` commits (offset 310) while its
  `SELECT id` is still open, and closes the SELECT only after sqlite-jdbc's next `begin`. SQLite
  keeps that read until the connection's next commit.
- **What it did in run 3:** at 19:47:44–46Z the walkers on B all crossed back, so B saved them.
  For the rest of the run nobody arrived on B, so nothing on B committed again.
  - All 22 copies into B failed, one every 8 s.
  - Each probe read "immediate free, exclusive: database is locked".
  - Copies into A worked, because A's loads commit through knox-ferric.
- **The same in SQLite alone** (Python's sqlite3, SQLite 3.40.1, journal TRUNCATE, an emulated
  server saving every 50 ms, three times each):
  - with the stock order, the copy was blocked for the whole 1 s;
  - with one commit after each save, it got through on the first try;
  - the emulated server lost 0 of 30 saves either way.
- **The ask** went to knox-server at 20:05Z: under `KNOX_FERRIC_PLAYERDB_COMMIT`, one commit after
  the save, and one after `getNetworkUserSteamID`, which has the same order. The note is
  `NOTE-frontdoor-ask-playerdb-save-commit.md` in the group's notes folder.

**Views:** `views/frontdoor-border-main3-1951Z.png`. Run 2's is in its keep dir (`border.png`).

**Control 1, the line out of reach (20:16–20:19Z, keep `keep-cross-border-out-20261129T202017Z`):
CONTROL HELD.**
- The same setup as run 3, with the line at x = 7500. The walkers reach about 7444.
- Results: 0 crossings started, 0 helper calls, 0 kicks, 1 connect per client, 0 server saves
  lost, end rows 36 of 36.
- View: `views/frontdoor-border-out-2016Z.png`.
- A first try at 20:04Z did not run. Another session's workspace build had replaced
  `target/release/knox-frontdoor` with a build without `terminate`, so the door exited at once.
  `layers.sh` now builds the door into its own `target/knox-frontdoor-terminate`.

**The end snapshot read "no reply" in every border run.** The door's `players` reply is about
11 KB with 36 players, and macOS caps a UDP datagram at 9,216 B (`net.inet.udp.maxdgram`). The
reply now goes in pieces of at most 8,000 B, each but the last ending with a line `more`, and
layers.sh's `ctl` reads them all. It is unit-tested and not yet run. The verdicts did not depend on
the snapshot: the judge takes names from the door's log.

**The door's suite**, `crates/knox-frontdoor/check.sh` (the owner's 19:52Z instruction), runs
clippy with `-D warnings` on both builds, the tests and the tools' syntax: FRONTDOOR CHECK OK. It
fixed 4 lints: `wrong_self_convention`, `let_and_return`, `redundant_closure` and `type_complexity`.

**Both controls on the new pin: CONTROL HELD.**
- **The line out of reach** (22:03Z, `keep-cross-border-out-20261129T220634Z`): 0 crossings, end
  rows 36 of 36. View `views/frontdoor-border-out-2203Z.png`.
- **Hysteresis and dwell off** (22:17Z, `keep-cross-border-nohyst-20261129T222025Z`): the three
  pacers that head east crossed 181, 180 and 180 times, against 0 in run 5. All 877 crossings
  switched, with a gap p50 of 43 ms and a max of 170 ms. View `views/frontdoor-border-nohyst-2217Z.png`.

**Against one server** (the release gate, section 6): the same players straight to server A
(22:25Z, `keep-cross-border-direct-20261129T222846Z`), set beside the two door runs in
`NOTE-frontdoor-vs-one-server.md` in the conductor's notes folder, with the view
`views/frontdoor-vs-one-server-2230Z.png`.
- Through the door with no crossing: nothing lost, the same messages, and up to about 1.2 ms of
  delay added at p50 (client to server p99 up to 15 ms, cause not investigated). The door used
  0.40% of a core a player.
- With crossings: a 45 ms silence per crossing, and 40% fewer updates from other players, since
  those on the other server are not sent.
- More players than one server holds: not shown on this machine.

**Harness changes on the way:**
- `KNOX_LAYERS_BORDER_MODE=direct`, the baseline.
- The door's `latency` command and the window's CPU line.
- The lock-fairness rule (the conductor's decision 37): yield to listed waiters, list the own
  wait, ask every second.
- The `~/Zomboid` guard: it runs after the keep, and tells the conductor's real-game writes from
  a write of the run's own.

**NOT RUN:**
- the real client walking across.

### The client-to-server tail: found and fixed (2026-11-29 22:35Z to 2026-11-30 00:34Z)

Section 6.C's bar (RELEASE-GATE.md) is that the door adds 2 ms or less at p99 each way to a
game message. The yardstick is one server's own round trip at p99, under 2 ms, as its clients
see it straight to A. Before this work the door added up to 14.7 ms at p99 client to server.

**DONE: the cause, in three parts.** View: `views/frontdoor-tail-fix-0025Z.png`, plus
`frontdoor-tail-2250Z.png` for the slow passes by step.
- **The headline 10 to 15 ms was mostly RakNet's own datagrams.** Acks and pings from the
  clients are consumed by the door and forwarded nowhere. For a player, the figure that counts
  is datagrams that carry a game message, and that is now measured on its own.
- **Cause 1, a client's message waited behind every other player's server traffic.**
  - A message was queued for its server when it came in. It reached the server's socket only
    when the loop's `pump_servers` came to that player, after reading and relaying every
    earlier player's server datagrams.
  - In a burst from the servers (up to 7,554 messages in one pass, at the same moments in every
    run), that is 10 to 64 ms.
  - **Fixed:**
    - `send_up_now` polls the player's own server session right after its client datagram,
      so the message leaves at once. The session's events (once connected, only a close) wait
      for `pump_servers`, kept with their backend.
    - `pump_servers` also takes the client datagrams that came in meanwhile between players.
- **Cause 2, the door's thread waited for a CPU core.** Many slow passes spent 5 to 100 ms in
  one step with little or no work.
  - **The trace's file writes are ruled out.** Each write is now timed (`trace file writes` in
    the `latency` reply and in every slow-pass line): p99 100 µs, and at most 370 µs inside any
    slow pass.
  - **Proven with load added by hand.** The same 60 s run with 10 busy loops of my own (load
    average 83 against 17.6, 23:50Z) went from 8 slow passes to over 60, nearly all of them
    low-work, the longest 469 ms, with game messages at p99 50 ms or more.
  - **Not fixed: it belongs to the machine.** The servers' own threads wait the same way:
    straight to A, a client's worst round trip is 40 ms.
  - Raising the door thread's priority takes one FFI call (a QoS class). The conductor allowed
    it (2026-11-30 01:30Z); built and measured in "The door under machine load", below.
- **Cause 3, the loop's 1 ms period.** The loop waits up to `--poll-us` for a client datagram
  before reading the server sockets again, so a server datagram could wait that long.
  - **Changed:** with `--terminate` the default is now 250 µs. The plain relay keeps 1000 µs.

**The runs.** 60 s each, line out of reach, 36 load clients, `keep-cross-border-out-<tag>-*`:

| run | build | game message, client to server, p99 | server to client, p99 (upper bound) | all client datagrams, p99 | door CPU | machine load (1 min, median) |
|---|---|---|---|---|---|---|
| tail (22:35Z) | before | 6.1 ms | 3.5 ms | 50 ms or more | 12.5 s | not recorded |
| tail-asis (22:46Z) | before | 2.7 ms | 2.35 ms | 14.4 ms | 10.6 s | 17.6 |
| tailtw (23:35Z) | before, writes timed | 0.95 ms | 2.05 ms | 10.05 ms | 8.2 s | 17.6 |
| tail-busy10 (23:50Z) | before + 10 busy loops | 50 ms or more | 3.55 ms | 50 ms or more | 13.2 s | 83.2 |
| tailfix (00:00Z) | send at once | **0.35 ms** | 2.05 ms | 8.95 ms | 7.7 s | 10.3 |
| tailfix2 (00:15Z) | send at once, repeat | **0.30 ms** | 2.05 ms | 5.2 ms | 8.0 s | 10.2 |
| poll-us-250-tailfixp (00:21Z) | + 250 µs period (now the default) | **0.65 ms** | **1.30 ms** | 11.2 ms | 12.7 s | 12.8 |

- **6.C, measured: the door adds under 2 ms at p99 each way to a game message.**
  - Margins: 1.35 ms up and 0.7 ms down. The down figure is an upper bound, so the true margin
    is larger.
  - What the clients saw: 0 lost, and the longest silence per player p50 56, p90 78, max 93 ms,
    against 68 / 88 / 172 straight to A.
- **The cost:** door CPU rose from 0.37% to 0.59% of a core per player at the 250 µs period.
- One run each for the fix with and without 250 µs, and the machine's load moved between runs.
  The before runs, at load 17.6, ranged from 0.95 to 6.1 ms; the after runs, at load 10 to 13,
  from 0.30 to 0.65 ms. Part of the gain could be the quieter machine. Load alone did not cause
  the tail, though: in the fixed build the burst passes no longer hold back client messages.

**The border, rerun on the new build (run 6, `keep-cross-border-main-main6-20261130T003413Z`,
00:28Z): BORDER PASSED.**
- 336 of 336 switched, 0 refused, end rows 36 of 36, 0 SQLITE_BUSY, slots named 326 and 317.
- In the 180 s with crossings, game messages up p99 1.95 ms, down p99 1.35 ms.
- Door CPU 0.57% of a core per player; machine load median 17.3, max 31.5.
- **The crossing gap:** p50 44, p90 58, **p99 181, max 255 ms**, against run 5's 45 / 55 / 108 /
  153.
  - The tail is the **opening rush**. When the harness turns the border on, 11 players already
    past the line switch within about 300 ms. Those 11 have gaps p50 115, max 255 ms (run 5:
    84 and 153).
  - **The other 325 crossings: p50 44, p90 55, p99 75, max 127 ms** (run 5: p99 68, max 75).
    These are within 6.B's bar (p99 88 ms or less, max 172 ms or less).
  - Whether the slower rush is the new code or the busier machine is **not separated** (one run
    each). A rush like this happens in play only if a group crosses at the same moment.

**NOT RUN:**
- the real-client sitting (prepared: `NOTE-frontdoor-real-walk-sitting.md`, waiting on a
  `pz-live` switch that runs Lua in the world);
- the stock reconnect;
- a paired rush test, to separate code from load.

### Players across the line seen through the door (open 7, step 1; 2026-11-30 00:45Z to 01:05Z)

Under the scorecard's rule 5, a loss the player would notice has to be solved, and players near
the line not seeing each other was one. `docs/BORDER.md` open 7 has the design, what was read in
the jar, and the paired table.
- **What the door does** (`mirror_hold`, `mirror_list`, `mirror_left`, and the copy in
  `client_message`; on with a border, off with `--border-no-mirror`):
  - it keeps every player description a server sends;
  - it holds back what would make a player appear twice or vanish at a crossing;
  - it sends a client any cluster player's description the client lacks;
  - it tells clients when a player leaves the cluster;
  - it copies a player's own movement to clients on the other server within 60 tiles.
- **Measured, paired:**
  - other players' updates per player 24,078 with the mirror, 14,518 without, against one
    server's 24,044;
  - both BORDER PASSED;
  - 10% more door CPU;
  - gap p99 89 and 105 ms.
  Keep dirs `keep-cross-border-main-main7mirror-20261130T005148Z` and `-main7nomirror-*`.
- **At that machine load (35 to 39), 6.C failed in both:** game messages up p99 5.9 ms with the
  mirror and 2.2 ms without. The longest silence per player was 187 to 232 ms in both, against 68
  on one server. That is the thread waiting for a core (see the tail section). One run each; the
  mirror's share is not separated.
- **NOT RUN:**
  - the real client seeing a body across the line;
  - a run where players join on both servers, so that the door must send descriptions.
- **Real client, run 1 of the sitting (04:27Z): the bodies FAILED; two fixes since, NOT RE-RUN.**
  `docs/BORDER.md`, open 7, has the details:
  - the copy now names the player by his online id, as his server would, not by the client's
    local index 0;
  - a client's PlayerDataRequest (15) now takes that player off its list, so the server's answer
    is no longer held back.

### A party of 8 crossing together (6.B; the conductor's check, 2026-11-30 01:19Z to 01:25Z)

The conductor's ruling: a party crossing within a second or two is ordinary play, so 6.B has to
hold for it. (The rush when the border is turned on is artificial and not chased.)
- **The harness:** `KNOX_LAYERS_BORDER_PARTY=8`.
  - The border goes on before anyone joins.
  - Then three waves, 20 s apart, each of 8 new players. They walk from the spawn, 3.5 tiles
    west of the line, to x = 7412 side by side at 6 tiles/s, crossing within about a second of
    each other.
  - Wave k is one load-client process of 8k clients; its first 8(k−1) draw the earlier waves'
    guids and are refused by design.
  - Built on the current door, with the mirror on.
- **Two runs** (view: `views/frontdoor-party8a-0120Z.png`):

  | run | load | crossings | gap p50 / p90 / p99 / max |
  |---|---|---|---|
  | party8a | 13.0 | 24 of 24 | 47 / 54 / 64 / 67 ms |
  | party8b | 6.6 | 24 of 24 | 42 / 52 / 58 / 58 ms |

  - Both BORDER PASSED: end rows 24 of 24, 0 SQLITE_BUSY, slots all named, 0 decode errors.
  - 6.B's bar (p99 88 ms or less, max 172 ms or less) holds with margins of 24 to 30 ms at p99
    and 105 to 114 ms at max.
- **Caveats:**
  - Both runs were on a quiet machine (load 6.6 to 13). The main runs had load 17 to 52.
  - With only the parties on the servers, the servers were lightly loaded.
  - The judge's line "clients: logs 0" in both was a harness bug: the folders' paths hold a
    space and were split. Fixed, by passing them as an array. Checked by hand with the judge's
    rule: 24 party logs a run, one RakNet connect each, 0 kick lines.

### The door under machine load: the thread priority raise (6.C; 2026-11-30 01:30Z to 02:37Z)

The conductor's decision (01:30Z): a door in a cluster shares its machine with busy game servers,
so 6.C must hold under load. One `unsafe` function was allowed for this.

**Built** (`src/priority.rs`):
- `raise_this_thread` is the crate's one `unsafe`, with a SAFETY comment and one named
  `#[allow(unsafe_code)]`.
  - macOS: `pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0)`.
  - Linux: `setpriority(PRIO_PROCESS, 0, -10)`, the calling thread's nice value. No real-time
    class. It needs `CAP_SYS_NICE` or a raised `RLIMIT_NICE`; without either it is refused.
  - Anywhere else: not raised.
- The inbound threads and the terminate loop call it at start. Each logs one line,
  `thread priority: <thread>: raised (...)` or `not raised, runs at its usual priority (<why>)`,
  and runs on either way. `--no-raise-priority` turns it off.
- **`forbid` became `deny` at the crate root.** `forbid` admits no `allow`, so one allowed
  function is impossible under it. With `deny`, any other `unsafe` is still a compile error.
  `main.rs` keeps `forbid`.
- `check.sh` passes, and clippy passes for `x86_64-unknown-linux-gnu`, so the Linux branch
  compiles. It has not run on Linux: NOT RUN.

**Measured, paired.** 60 s, line out of reach, 36 load clients, with 10 busy loops (`yes`) for the
whole run, in the order off, on, off, on (`tools/prio-ab.sh`; keep dirs
`keep-cross-border-out-*prio-{off,on}-{a,b}-*`):

| run | load (1 min, median) | game message up, p99 | up, max | down p99 (upper bound) | slow passes | door CPU |
|---|---|---|---|---|---|---|
| off a (01:43Z) | 51.7 | 1.45 ms | 31.9 ms | 2.25 ms | 32 | 14.0 s |
| on a (02:11Z) | 33.4 | 1.35 ms | 36.7 ms | 2.35 ms | 14 | 13.2 s |
| off b (02:26Z) | 30.6 | 1.80 ms | 42.6 ms | 2.25 ms | 32 | 14.6 s |
| on b (02:37Z) | 24.5 | 1.25 ms | 26.5 ms | 2.05 ms | 17 | 15.9 s |

- **Up, game messages: off 1.45 to 1.80 ms, on 1.25 to 1.35 ms.** The two sides do not overlap.
  The load fell from run to run, though, so the fair pair is off b / on a, at about the same load
  (31 and 33): 1.80 against 1.35 ms.
- **Slow passes halved:** 32 and 32 off, 14 and 17 on.
- **No change:** the maximum (26 to 43 ms either way), down p99 (2.05 to 2.35 ms), and door CPU.
- Both threads were raised in both "on" runs. Both log lines say so.
- **6.C under this load: up meets the bar on both sides** (under 2 ms at p99), with margins of
  0.65 to 0.75 ms on, and 0.2 to 0.55 ms off.
  - Most of the gain from the "50 ms or more" of 23:50Z came from the send-at-once fix, not the
    priority.
  - **Down does not meet the bar**: 2.05 to 2.35 ms, the same on and off.
    - **Corrected 04:10Z:** this figure is a percentile of passes, not of messages, so it is
      not an upper bound on a message's delay.
    - Measured per message, the tail is far longer: see "Down, per message", below.
- What the clients saw: 0 lost; the longest silence per player, at p50, was 70 to 129 ms in
  every run. The server's own pauses under load show in both columns.

**NOT RUN:** the raise on Linux, and with the real client.

### Down, per message: the server-to-client delay measured exactly (6.C; 2026-11-30 03:00Z to 04:10Z)

The conductor asked for the down direction to be measured exactly instead of bounded.

**Built** (`src/terminate/engine.rs`; the `latency` reply gains these fields):
- Each server datagram is stamped when the door reads it, and every message it carries keeps the
  stamp. When a message is queued for its client, the stamp goes on that player's list.
- After each send pass to the clients, a client whose RakNet send queue is now empty has had
  every queued message sent in this pass. Each one is timed to the last datagram sent to that
  client in the pass: a few µs over at most. That is `down, each server message read to sent on
  to the client`.
- A message held back by RakNet's send window is timed when the queue is next empty, as an upper
  bound, and kept apart. There were none in any run.
- Other players' movement (PlayerUpdate 13/14) is also timed on its own.
- **Not exact: the wait in the door's socket before the read.** Getting the kernel's own receive
  time needs `recvmsg`, so another `unsafe` call. Instead, the time from when that socket was
  last found empty to the read is reported, as an upper bound.

**Measured.** 60 s, line out of reach, 36 load clients, raise on (`tools/prio-ab.sh`, keep dirs
`keep-cross-border-out-down-*`):

| run | load | per pass (the old figure), p99 | **every message, read to sent, p99 (max)** | **movement 13/14, p99** | socket wait bound p50 / p90 / p99 |
|---|---|---|---|---|---|
| down-quiet (03:10Z) | 12.1 | 1.15 ms | 22.4 ms (76) | not split | 0.50 / 0.90 / 35 ms |
| down-busy-a (03:26Z), 10 busy loops | 62.1 | 2.30 ms | 31.7 ms (60) | not split | 0.65 / 1.7 / 27.8 ms |
| down-busy-b (03:41Z), 10 busy loops | 79.7 | 2.20 ms | 16.0 ms (61) | not split | 0.65 / 1.55 / 18.7 ms |
| down-split-quiet (03:55Z) | 5.7 | 0.80 ms | 12.0 ms (46) | **0.65 ms** | 0.45 / 0.65 / 10.7 ms |
| down-split-busy (04:04Z), 10 busy loops | 33.6 | 2.10 ms | 49.5 ms (126) | **1.95 ms** | 0.65 / 1.7 / 50+ ms |

**6.C down, all game messages: FAILS** on a quiet machine too, at p99 12 to 49 ms against the
2 ms bar. **Other players' movement meets it from the read to the send**: 0.65 ms quiet,
1.95 ms loaded. The wait in the socket before the read is still to be added; its bound's p90 is
0.65 ms quiet and 1.7 ms loaded. So movement's full delay is not proved under the bar under load.

**The cause:**
- **The old figure counted passes, not messages.** A rare long pass carries thousands of
  messages, so per message the tail is 15 to 25 times longer than per pass.
- **The long passes are ObjectModData (199) bursts.** The server sends 414 of them to every
  player at once: 24 × 414 = 9,946 at t = 9 s, 36 × 414 = 14,908 at t = 47 s, at the same
  moments in every run (`javap`: `ObjectModData`, `ObjectModDataPacket`). This is the server's
  own broadcast, so it happens in ordinary play.
- **The door handles a burst on one thread.** In `slow pass` lines, a pass with 6,585 messages
  took 35 ms: 18 ms reading the servers and 16 ms sending to the clients.
- **The profile** (`sample` during the t = 47 s burst, `sandbox/layers/door-burst-sample.txt`):
  of the loop thread's busy samples, 386 were `recvfrom` and 141 `sendto`, about two thirds of
  its work. The Rust code is a small part.
  - Every pass reads all 36 server sockets, empty or not, because std cannot ask which one has
    data.
  - Every server datagram read sends an ACK at once. That is the load client crate's RakNet
    (`poll_transmit` after each datagram), which the door uses and may not change.
  - The run that was sampled is not in the table: `sample` pauses the process it reads, so that
    run's latency figures are not valid.
- **Movement mostly misses the bursts.** Two bursts a minute hold about 1% of all messages, and
  they are almost all ObjectModData.

**Ways to fix it, not built:**
1. **Several loop threads, each with its own share of the players.** No `unsafe`. A burst's work
   would split across threads. 6.A needs this anyway: at 254 players one thread's burst would be
   about 7 times longer.
2. **Readiness: read only the sockets that have data** (kqueue or epoll). This needs another
   `unsafe` function or a dependency, so it is the conductor's call. It removes the empty reads,
   which are most of the `recvfrom` time between bursts.
3. **One ACK per drain instead of per datagram.** This needs a change in knox-loadclient's RakNet
   (rust-load-client's crate).

### The door's loop in shards (6.C, decision (a); 2026-11-30 04:12Z to 05:30Z). NOT IN THE TREE

The conductor's decision (a): split the loop across threads, by server connection, with each
player's messages kept in order on one thread. Built in a copy of the crate, not yet in this tree.
- **How it splits:** `--shards N`. The receive thread sends each client's datagrams to one shard,
  by its address. Each shard has its own front RakServer and its own upstream sockets.
- **Shared between shards:** slots, gate, descriptions, online ids, and the door's player count.
  The mirror crosses shards by mail.
- **Commands** go to every shard, and the answers are merged.
- **Two bugs found on the way, both fixed:**
  - RakNet's "already connected" check held only within one shard. The pacers' repeated guids got
    in on other shards: 56 players against 36. Now a connection request whose guid is connected
    anywhere goes to that guid's shard, which refuses it as one door does. A race is left: two
    requests with one guid in the same instant, before the first connects.
  - The mirror fix (open 7), the same as in this tree.
- **Paired, the same build (`door-shards-0506g`), 36 players, bursts in every run, 60 s each,**
  p99 per message (ms):

  | | 1 thread quiet | 4 threads quiet | 1 thread busy | 4 threads busy |
  |---|---|---|---|---|
  | up, client message | 2.9 | 1.85 | 12.4 | 3.8 |
  | down, each server message | 11.3 | 12.65 | >= 50 | 22.15 |
  | down, other players' movement | 0.6 | 0.45 | 7.5 | 3.4 |
  | down, wait in the socket before the read (upper bound) | 10.6 | 7.35 | >= 50 | 19.2 |
  | door CPU in the window (s) | 8.8 | 13.2 | 14.8 | 20.4 |

  Busy = 10 busy loops on the 12-core machine, load 40 to 50. View: `views/frontdoor-shards-0530Z.png`.
- **What it shows:**
  - Under load, 4 threads cut every p99 by about half or more.
  - Quiet, down per message stays about 12 ms with either. It is the ObjectModData bursts (414
    messages to every player at once), not the thread count.
  - 6.C still FAILS for down. Up passes quiet with 4 threads (1.85 ms) and fails busy (3.8 ms).
  - The cost: 50% more door CPU, quiet, and 38% more busy.
- **One run each.** The first pair (04:40 to 05:03Z) is void: unequal players (the guid bug), and
  a client running during the quiet 1-thread run.
- **NOT RUN with shards:** a main border run (crossings), the party runs, the real client.
- **Next, by the conductor's decisions:** (c) one ACK per drain (load client r12) is not in yet. If
  (a) and (c) still leave down over 2 ms, the profile goes to the conductor; mio is the candidate.

### One ACK per drain (c), the set with shards, and the profile of the quiet tail (6.C; 2026-11-30 06:42Z to 07:40Z)

- **(c) is in the tree.** Each server session holds its ACKs up to 10 ms and sends them as one run
  of ranges, as the game's own libRakNet does (load client r12, `set_coalesce_acks`).
  - Every pass polls every session, at least once per `poll_period` (1 ms), so a held ACK goes
    out on time.
  - On by default; `--no-coalesce-acks` gives one ACK datagram per datagram read.
  - **Only once the player is in the world on that session** (08:00Z, after rust-load-client's
    correction). Holding from the start doubled the time to the world on a stock server
    (knox-server's pair: p50 128 against 62 ms), because the server waits on each ACK in the
    login exchange.
    - The first session switches when it relays the player's own ConnectedPlayer.
    - A crossing session switches at the switch, after the door has run its login.
    - Each switch is a trace line, `acks ... held from here`.
    - The set above (06:42Z) held ACKs from the connect, so its time-to-world figures are not the
      door's as built now. Its delays in the world are.
- **The set.** One binary (`door-shards-0619c`), 36 players in every run, bursts in every run,
  60 s each, one run per cell. p99 per message (ms), quiet / busy:

  | | base: 1 thread, ACK per datagram | candidate: 4 shards + (c) | (c) alone |
  |---|---|---|---|
  | down, each server message | 10.1 / 25.35 | 14.25 / 11.85 | 9.7 / 28.75 |
  | down, other players' movement | 0.5 / 1.35 | 0.4 / 1.0 | 0.35 / 1.05 |
  | up, client message | 2.6 / 9.8 | 3.05 / 4.4 | 3.65 / 15.0 |
  | door CPU in the window (s) | 8.6 / 14.2 | 13.7 / 20.6 | 7.75 / 15.0 |

  - The candidate: main border BORDER PASSED, 112 of 112 switched, gap p99 158 / max 171 ms (the
    one-thread guard check: 152 / 179). 0 copies naming another player, no shared online ids.
  - **Against 6.B** (gap p99 ≤ 88, max ≤ 172), split as in BORDER.md run 6. The opening rush is
    the 11 crossings that start within 0.16 s of the border turning on. The next crossing starts
    1.3 s later in every run.
    - Ordinary crossings PASS in all three: guards 58 / 59, shards 72 / 74, steps 1+2 (10:26Z)
      60 / 63, as p99 / max.
    - The rush FAILS on p99 in all three: guards 176 / 179 (max fails too), shards 170 / 171,
      steps 1+2 121 / 122.
    - The helper's save is also slowest in the rush: up to 165 / 162 / 182 ms, against 138 / 143 /
      120 for ordinary crossings. The door's share of the rush gap is not separated.
    - Script: the scratchpad `rush_split.py`, which pairs crossings the same way the judge does.
    Parties of 8: BORDER PASSED, 24 of 24, gap max 64 ms.
  - **The conductor's decision:** (c) stays in, since it saves about 10% CPU and costs nothing
    measured. Shards stay out: they win only the busy tail, and lose quiet down and up at +59% CPU.
  - **6.C down still FAILS** in all three builds. Movement passes, quiet and busy.
- **The profile** (`sample` on the door, 5 s across the t = 47 s burst; those runs' latency does
  not count). Files: `sandbox/layers/sample-prof-{base,cand}.txt`.
  - Base loop thread, 2,276 samples: waiting for client datagrams 52%, `recvfrom` on server
    sockets 23%, `sendto` 10%, RakNet and clocks the rest.
  - Candidate, 4 loops, 7,676 samples: waiting 68.5%. `recvfrom` 1,351 samples (base 529): each
    loop polls all its sockets every pass, mostly empty. That is the candidate's extra quiet cost;
    the hand-off between shards does not show.
- **Where the quiet 10 to 14 ms goes** (the door's slow-pass lines, base quiet run):
  - In the burst, passes last 11 to 16 ms. Reading takes 5.1 to 6.6 ms (2.4k to 3.6k messages,
    ACKs included); sending to the clients takes 5.8 to 9.1 ms.
  - A pass reads everything, then sends everything, so a message read early waits out the whole
    pass. The p99 is about the length of a burst pass.
  - With shards: 5 to 7.6 ms per shard pass, two in a row, about 90% of it sending.
- **Options, for the conductor:**
  1. Send as you go: flush a player's client after reading his server socket. The wait is then
     bounded by one player's share of a burst. This needs a one-peer flush in RakServer
     (rust-load-client's crate).
  2. Readiness (decision (b), mio): read only sockets with data.
  3. Not "read less per pass": that moves the wait into the socket, where the per-message figure
     cannot see it.
- **The conductor's decision (07:45Z):** 1 first (rust-load-client builds the one-peer flush,
  opt-in, with a test), then 2. Each step is measured with the same set, the base beside it, and
  the margin against 2 ms reported. Shards stay out.
- **Step 1, send as you go (built 08:10Z; measured in the next section):** after each player's server socket is
  read, his messages go on to his client at once (`RakServer::flush_peer`, load client r13), and
  are timed there. `--no-send-as-you-go` gives the end-of-pass send, for the base. A frozen copy
  for its measurement set is in the scratchpad (`step1work`).
- **Step 2, readiness (built 08:50Z; measured in the next section):** each pass asks the poller which server sockets
  are readable (one `kevent` on macOS, `epoll_wait` on Linux) and reads only those.
  - `--no-readiness` tries every socket, as before.
  - The crate is `polling` =3.11.0 (Apache-2.0 OR MIT). Its `add` is `unsafe`: a socket must
    leave the poller before it closes.
  - `src/terminate/watch.rs` holds that one call. `Watched` owns the socket outright and
    deletes it in `Drop`, which runs before the socket closes. A failed delete is logged.
  - **Level-triggered, on purpose:** a socket with data left is reported again, so a pass that
    stops early cannot strand a datagram. Oneshot (polling's default) or edge mode would.
  - **Tests:**
    - a dropped `Watched` never fires for the next socket on its fd;
    - level mode reports a socket again while data is left.
    - The control registers a socket with the raw call, closes it without deleting, and opens a
      new socket on the same fd number. On this Mac (kqueue) no stale event came: kqueue drops
      a descriptor's registrations when it closes. The hazard is epoll's (Linux), where
      registration follows the open file and not the number, so it cannot be shown here.
    - The fd number is reused only when the tests run one at a time
      (`--test-threads=1`); in parallel the control reports "no comparison".
    - **Open: the guard is untested on Linux (epoll),** where the hazard lives and where real
      servers mostly run. A Linux machine is not authorised. The test is written to run there as
      it is, when a Linux run is allowed.
- **Platform fact, not built for:** this Mac sends one `sendto` per datagram, since macOS has no
  `sendmmsg`. Linux has `sendmmsg`, which sends many datagrams in one call, so the send floor
  measured here is the Mac's.

### Steps 1 and 2, measured (6.C; 2026-11-30 09:41Z to 11:56Z)

- **The set:**
  - One binary, `sandbox/layers/door-s12-0939`, on load client r13. Its flags give the three
    builds: base (`--no-send-as-you-go --no-readiness`), step 1 (`--no-readiness`), steps 1+2
    (no flag).
  - 36 players, the ObjectModData bursts in every run, 60 s, line out of reach. Busy = 10 busy
    loops, started at the lock with a 600 s warm-up (`KNOX_LAYERS_WARM_S`).
  - **Two sets**, so each figure has its run-to-run spread: the first 09:41Z to 10:23Z, the second
    10:33Z to 11:55Z. In the first set, s-12-quiet and s-base-busy overlapped another session's
    builds; they are listed, not judged.
  - The second set has the per-second sampler: own versus foreign load in `load.txt`. Foreign
    load above 2 cores: 3 and 2 of 58 seconds in the two base and step 1 quiet runs (Spotlight),
    none in the other four.
  - **The sampler's cost:** 3.52 s CPU per 60 s measured alone (the old one 2.71 s), about 0.06
    of a core on 12. It is not measured inside each run.
  - **Lost and rerun:** four second-set cells (r-12-quiet and the three busy runs) at
    10:38-11:15Z. The foreign stamp did `FOREIGN_S=$(grep -c ...)`, and `grep -c` exits 1 on a
    count of 0, so under `set -e` it ended every run that had no foreign load, before the delay
    stamp. Fixed with `|| true`; the four were rerun at 11:16-11:55Z.
- **p99 per message (ms), first set / second set:**

  | | base | step 1 | steps 1+2 |
  |---|---|---|---|
  | up, client message, quiet | 4.05 / 2.05 | 0.30 / 0.40 | (0.35 loaded) / 0.25 |
  | up, client message, busy | (3.85 loaded) / 14.8 | 1.25 / 0.95 | 1.00 / 1.35 |
  | down, each server message, quiet | 9.25 / 9.45 | 0.60 / 0.65 | (0.45 loaded) / 0.55 |
  | down, each server message, busy | (21.85 loaded) / 32.9 | 0.80 / 0.65 | 1.05 / 0.95 |
  | down, movement 13/14, quiet / busy | 0.40-0.45 / 1.2-1.3 | 0.05 / 0.10 | 0.05-0.10 / 0.10 |
  | socket wait, UPPER BOUND, quiet | 13.2 / 7.1 | 18.65 / 12.9 | (17.9) / 13.85 |
  | socket wait, UPPER BOUND, busy | (18.8) / 45.5 | 30.4 / 23.35 | 35.4 / 24.15 |
  | door CPU (s), quiet | 8.00 / 7.92 | 8.35 / 8.16 | (8.65) / 6.66 |
  | door CPU (s), busy | (13.21) / 12.67 | 12.62 / 12.68 | 11.03 / 10.43 |
  | time to the world (ms, median / max), quiet | 43/133, 43/162 | 42/157, 42/135 | 40/127, 43/127 |
  | time to the world (ms, median / max), busy | (64/717), 56/225 | 55/236, 53/194 | 58/257, 56/211 |

- **Read to sent, against 2 ms:** steps 1+2 PASS quiet and busy in both sets. The worst figures
  are up 0.35 quiet and 1.35 busy, down 0.55 quiet and 1.05 busy, so the margins are 1.45 ms
  quiet and 0.65 ms busy. The base fails in every cell, up to 32.9 ms down busy.
  - Step 1 makes the read-to-sent change. Step 2 changes it by no more than the run-to-run
    spread.
  - Step 2 saves door CPU under load: 11.03 and 10.43 s against 12.6 to 12.7 s, about 15%, in
    both sets. Quiet, the spread (6.66 to 8.65 s) is larger than any effect.
- **Time to the world:** no change beyond the spread. Holding ACKs only once the player is in
  the world costs nothing here.
- **The wait in the socket before the read: NOT PROVED under 2 ms.** This figure is an upper
  bound: the time from when the socket was last found empty to the read. Its p99 is 7 to 46 ms
  in every build, and higher with step 1 than without (13 to 19 against 7 to 13 quiet).
  - With step 1 the sends happen inside the pass, so later sockets are read later after their
    last check. Whether the real wait grew, or only the bound, is not known.
  - The real time needs the kernel's receive timestamp (`SO_TIMESTAMP` through `recvmsg`), which
    would be a third `unsafe` site. That is the conductor's call.
- **View:** `views/frontdoor-steps12-1156Z.png`.
- **Script:** `cells.py` in the scratchpad gives the table above from `border-<tag>.out`.

### The socket wait measured (6.C; 2026-11-30 13:05Z to 14:46Z)

- **How:** `--features socket-time`, a measurement build that is never shipped.
  - `src/terminate/stamp.rs` turns on `SO_TIMESTAMP` for each server socket, reads with `recvmsg`,
    and takes the kernel's arrival time from the control message. The wait is the read time
    minus that arrival time, per datagram.
  - libc =0.2.191, already in the lock. Two unsafe calls (`setsockopt` and `recvmsg`), each alone
    in its own function with `allow` on that function only. The control message is parsed in
    safe code.
  - nix would do it without our own unsafe. It waits for the owner's word in this session, since
    a download needs it.
  - Each message carries its kernel wait, so the build also gives "kernel receive to sent" per
    message: the true down delay.
- **Control (a)**, unit tests, 13:06Z:
  - a datagram held 7.54 ms by the test's clock measured 7.49 ms; one read at once, 29 us;
  - two datagrams sent 7.547 ms apart carried stamps 7.55 ms apart, so each stamp is its own
    datagram's;
  - with the option off, there is no stamp.
- **The cells:** one run each, 13:49Z to 14:46Z, 36 players, bursts in every run. Busy = 10 busy
  loops after the 600 s warm-up. p99, ms:

  | | base | step 1 | steps 1+2 |
  |---|---|---|---|
  | wait in the socket, measured, quiet | 2.85 | 7.05 | 11.0 |
  | wait in the socket, measured, busy | 10.25 | 35.4 | 33.4 |
  | **down, each message, kernel receive to sent, quiet** | **15.6** | **10.3** | **14.35** |
  | **down, each message, kernel receive to sent, busy** | **25.65** | **40.4** | **39.6** |
  | **down, movement 13/14, kernel receive to sent, quiet** | **0.80** | **0.70** | **0.70** |
  | **down, movement 13/14, kernel receive to sent, busy** | **4.25** | **3.00** | **3.65** |
  | (read to sent only, down, quiet / busy) | 10.1 / 12.5 | 0.55 / 1.65 | 0.70 / 1.55 |

- **6.C down, every message, with the wait: FAILS** in every build, quiet (10 to 16 ms) and busy
  (26 to 40 ms).
  - Step 1 moved the wait from the door's queue into the socket: read-to-sent fell from 10 to
    0.6 ms, and the measured wait rose from 2.85 to 7 to 11 ms. The total barely changed.
  - So a read-all-then-send pass was not measured. It is the base's order, and the base's total
    is the same.
  - The tail is the ObjectModData bursts: 9,946 and 14,908 messages in two bursts per run, which
    one thread forwards no faster than one `sendto` per datagram.
- **6.C down, other players' movement, with the wait:**
  - PASSES quiet in every build, 0.70 ms with steps 1+2 (margin 1.3 ms);
  - FAILS busy, 3.0 to 4.25 ms.
- **Control (b)**, the measured wait above the old upper bound: 4 to 34 datagrams per cell out of
  about 270,000, largest excess 3 us to 1.5 ms (busy, step 1).
  - Probable cause, not checked: the bound's "last found empty" time is read after the empty
    `recv` returns. A datagram that lands between the two is timed from too late, and a busy
    machine can pre-empt the thread there.
  - Readiness's `checked_at` is read before the check, so step 2's path cannot have this fault.
- **Cost (steps 1+2, read to sent, shipped build / measurement build):**
  - Quiet: up 0.30 / 0.35, down 0.55 / 0.70, door CPU 6.65 / 6.84 s. Within the spread.
  - **Busy: up 1.00 / 1.50, down 0.55 / 1.55: NOT within the spread** (the two earlier sets:
    up 1.00 to 1.35, down 0.95 to 1.05). So the busy measured figures carry about 0.5 to 1 ms
    of the measurement's own cost. That is small beside the 33 to 40 ms measured.
- **NOT MEASURED:** the up side's wait in the door's front socket (client datagrams before the
  read). This build stamps only the server sockets.
- **View:** `views/frontdoor-sockettime-1447Z.png`.

### Design note: what could bring the down path under 2 ms (2026-11-30 16:05Z, offline, before any cells)

The conductor's ask (14:50Z): measure first, then three levers, each with its bar written before
its cells. Nothing below is built.

**What goes down, from the trace** (st-on-12-quiet, every server message to a client, whole run):

| id | packet | messages | mean size | in the four burst seconds | RakNet class |
|---|---|---|---|---|---|
| 13 | PlayerUpdateReliable (movement) | 343,203 | 37 B | 22,593 | ordered, channel 5, alone |
| 40 | SentChunk (map) | 53,332 | 760 B | 6,676 | reliable, unordered |
| 199 | ObjectModData | 24,034 | 489 B | 24,034 (all) | ordered, channel 1 |
| 48 | ZombieSynchronizationUnreliable | 22,102 | 115 B | 1,445 | unreliable |
| 222 | ExtraInfo | 16,872 | 84 B | 14,934 | reliable, unordered |
| 297 | SyncRadioData | 9,726 | 26 B | 763 | ordered, channel 0 |
| 43 | RequestData | 6,588 | 1,037 B | 3,477 | reliable, unordered |
| 215 | ChunkObjectStateResponse | 6,046 | 91 B | 725 | reliable, unordered |
| 70 | VehicleUpdate | 5,849 | 26 B | 427 | ordered, channel 0 |
| 168, 169, 171 | PlayerStats, PlayerHealth, PlayerEffects | 2,726 to 5,433 | 41 to 163 B | under 400 each | ordered, channels 12, 14, 13 |

- Packet names are from the game's `PacketTypes$PacketType` (javap only); the ids are their ordinals,
  which match the load client's table.
- The four burst seconds (t = 9, 10, 46, 47 s) carry 63,125 messages, 20.4 MB, mean 323 B.

**1. Messages per datagram, down, today.**
- From the 36 load clients' own counters (5 s STAT lines; numbered datagrams in against game
  messages in):
  - the whole run: 1.56 per datagram quiet, 1.75 busy (median client);
  - the bursts, above each client's ordinary rate: **2.51 per datagram quiet, 2.38 busy**.
- The door already packs: RakNet frames go into one datagram up to the MTU (1,464 B payload,
  at most 16 frames). With step 1 each flush is one player's queue just after his server socket
  is read, so a flush holds only what that read brought.
- **The ceiling:** at 323 B mean plus about 10 B of frame header, a full 1,460 B datagram holds
  about 4.4. So packing cuts the burst's sends by **1.8 times at most** (2.45 to 4.4), not
  several times.

**2. The cost of one send** (C micro-benchmark, `sendbench.c` in the scratchpad; loopback, so the
kernel's receive side is inside the call, as in the door's runs; 100,000 calls round-robin over 36
peers, median of 5 rounds):

| datagram | `sendto`, one unconnected socket (the door now) | `send`, a connected socket per client |
|---|---|---|
| 64 B | 5.3 us | 2.8 us |
| 330 B | 5.5 us | 3.3 us |
| 800 B | 5.9 us | 3.2 us |
| 1,464 B | 5.4 us | 3.2 us |

- **Loaded machine:** the run was 16:00-16:02Z, with other sessions' Xcode and Next.js builds, a
  VM and a game server starting; the 1-minute load average was 28 to 460. Both modes ran
  alike, so the ratio, **about 1.7 times cheaper**, is the figure to use. The absolute
  microseconds are not a quiet machine's.
- **Connect per client on macOS, tested:** 36 sockets, each bound to the door's port with
  `SO_REUSEADDR` + `SO_REUSEPORT` and `connect()`ed to one peer. Each peer's datagram came to
  the socket connected to it (36 of 36, 0 to the unconnected socket). A datagram from a peer
  nobody is connected to came to the unconnected socket. A reply sent through a connected socket
  arrives from the door's port.
- **What that costs the design:** a client's datagrams then arrive on his own socket, not the
  front socket. So the door must read every connected socket (the poller, as step 2 does for
  servers), and the receive thread no longer sees them. That changes the up path, not only the
  send.
- Untested: whether `shutdown(SHUT_RD)` on a connected socket would leave its peer's datagrams
  to the front socket.

**3. The burst, in send work.**
- A burst tick brings ObjectModData to every player at once: 36 x 414 = 14,908 messages. At about
  2.45 per datagram that is about 6,100 datagrams.
- At 5.4 us each, that is **about 33 ms of sending on one thread**. Every message that arrives
  meanwhile waits in a socket or a queue. That matches the measured p99s, 11 to 14 ms quiet.
- With both levers: 6,100 x 2.45 / 4.4 = about 3,400 datagrams at 3.2 us, **about 11 ms**. That
  is about a third, an estimate, not measured.
- So, by these numbers, packing plus cheaper sends would bring all-messages quiet from about 14
  ms to about 5 ms, **not under 2 ms**. The reads (about 1.37 messages per server datagram, the
  server's own packing) are not touched by either.

**4. Latency-felt ahead of bulk.**
- **Latency-felt:** movement 13/14; zombies 46-49; vehicles 70; State 87; Equip 19;
  PlayerDamage, Stats, Health, Injuries, Effects and Xp 167-172; TimeSync 100, SyncClock 106,
  Ping 116.
- **Bulk:** SentChunk 40, RequestData 43, ObjectModData 199, ExtraInfo 222,
  ChunkObjectStateResponse 215, SyncRadioData 297.
- Every latency-felt class is on its own ordered channel or unreliable, apart from the bulk
  channels (R0 and RO1). So sending them first never reorders within a RakNet channel. RakNet
  promises no order across channels, so the game cannot rely on one.
- **The rule:**
  - Each pass reads each ready socket in slices, at most K datagrams per socket per round.
  - After each round it sends every latency-felt message at once.
  - Bulk waits in its queue and is sent in slices of at most B us of send work before the next
    read round.
  - Bulk is flushed once per slice for all its players, so it packs fuller. Lever 1 comes with it.
- Movement then waits at most one read round plus one bulk slice, not a whole burst.

**The levers and their bars, written before any cells:**
- **A. Latency-felt first, bulk in bounded slices** (4 above, with 1's packing for bulk).
  - **Bar: movement 13/14, kernel receive to sent, p99 ≤ 2 ms busy and quiet.**
  - Unchanged or better: all messages p99 (now 14.35 quiet, 39.6 busy), time to world (median
    40-43 ms), door CPU within the spread.
  - Bulk messages per datagram in the bursts reported (2.45 now). One set of cells, base beside.
- **B. A connected socket per client** (2). It changes the up path too.
  - **Bar: all messages p99 below A's,** and up read-to-sent and the front socket's measured
    wait within 2 ms.
- **6.C itself, the bar as written:** all messages p99 ≤ 2 ms quiet and busy, movement unchanged
  or better. **By the estimate in 3, A and B together do not reach it** (about 5 ms quiet). It
  stays FAILS unless the measured cells beat the estimate, or the burst itself changes. The burst
  is the game server's: ObjectModData to every player in one tick.
- **Proposed order:** A first. It is the only lever aimed at what players feel, and it needs no
  new sockets. Then B, only if A's cells leave all messages short of what B's estimate could
  close.
- **Also built, not yet run:** the front socket's stamp (the up side's wait), in the same
  `socket-time` build. FRONTDOOR CHECK OK at 16:02Z.

### Levers A and B, floor 2 and the rush fix: built (2026-11-30 16:18Z). Cells NOT RUN yet

All four are built into one tree: `sandbox/layers/door-a` (the shipped `terminate` build) and
`door-a-st` (the same plus `socket-time`). FRONTDOOR CHECK OK at 16:18Z, clippy clean, under my
own lock with no servers. The build first failed on two lints (a `loop` that clippy wanted as
`while let`, and an `assert_eq!` against `true` in the socket test); both were fixed before the
build that passed.

**A, felt first and bulk in slices** (`--no-felt-first` turns it off).
- Each pass reads at most `--read-slice` datagrams (default 16) from each server socket per
  round, then sends what is felt at once.
- Bulk is held per player and sent round-robin, at most `--bulk-slice-us` (default 500) of send
  work per slice and at most 32 messages a player before his queue is flushed.
- **Bulk:**
  - Reliable (unordered) SentChunk 40, RequestData 43, ObjectModData 199, ExtraInfo 222 and
    ChunkObjectStateResponse 215.
  - Everything on ordered channel 1, ObjectModData's channel. AddItemToMap 129 rides there too,
    so it is held with it and keeps its order.
- **Not bulk:** anything on another ordered channel, even a bulk id. SyncRadioData 297 shares
  channel 0 with Equip, so it is sent as it comes.
- A test pins the rule. The latency line reports bulk held, bulk sent, datagrams used (so
  messages per datagram), the largest queue, and slices cut short by the budget.

**B, a connected socket per client** (`--no-client-sockets` turns it off).
- The front socket is opened with SO_REUSEADDR and SO_REUSEPORT.
- Once a player is connected, the door opens a second socket on the same port, connected to that
  client. It goes into the same poller, and every send to that client goes through it.
- Strangers and new connections still arrive on the front socket.
- The calls are rustix 1.1.6's safe ones, so there is no new unsafe code. A test shows the peer's
  datagram arriving at its socket and anyone else's at the front socket.

**Floor 2: other players' held items and animations across the line** (docs/BORDER.md, open 7).
- **State 87:** the mirror now copies it as well as movement. The owner's id sits at body offset
  12, and the copy changes only that.
- **Equip 19, SyncClothing 17 and SyncVisuals 18:** copied from the owner's server's own output
  to clients on the other server who are in range and already know the owner.
  - The server writes these, and a lone player's Equip is not sent to anyone, so the door takes
    them from what the server sends to other players.
  - The same result seen within 1 s is sent once.
- `tools/border-judge.py` counts both kinds.
- **Which copy is taken:** the stock server sends each Equip about a player twice, about 10 ms
  apart, to every other client in range. It sends one copy to that player himself.
  - The door copies one client's stream, the carrier, repeats included. The same bytes from any
    other client within 1 s are the fan-out and are skipped.
  - The owner's own stream never carries.
  - `result_to_copy` holds the rule, and a test pins it.
  - Run 1 dropped the repeats as fan-out, so Equip arrived 51 of 96. Run 2 sometimes took the
    owner's single copy, so one actor was 51/96 and the other 103/103.
- **Shown working, run 3 (2026-11-30 17:44–17:59Z): FLOOR2 JUDGE OK.**
  - Setup: load client r15, `sandbox/layers/set-floor2.sh`, and layers.sh
    `KNOX_LAYERS_BORDER_FLOOR2=1`.
    - Two dressed actors walk onto B and act there: equip every 2 s, clothes every 3 s, walk
      states with stop-go 2:2.
    - Two observers stand on A at x = 7396, and a control stands on B.
  - Result: both observers got everything the control got about each actor, one for one within
    1 s, with nothing extra.
  - Per actor: Equip 99/99, State 63/63, SyncClothing 30/30, SyncVisuals 30/30. No copy named
    the wrong player.
  - Loaded: 1-minute load median 77, memory free 57%, no swap growth.
  - Kept in `keep-cross-border-main-floor2-20261130T175947Z`. View
    `views/frontdoor-floor2-1759Z.png`.

**The rush fix, `--border-at-once N` (default 1)** (docs/BORDER.md, the rush).
- At most N crossings from one server may be between the `cross` sent to the helper and its
  `go` (the leaving server's save written).
- The rest wait on the server they are on, deepest past the line first, with no gap. The trace's
  `cross` line says how long each one waited.
- **`--border-holds-at-once N` (default 4):** at most N held logins open on one server at once,
  deepest past the line first.
- **A crossing also waits while held logins are opening on its target server.** Only logins
  opened in the last 2 s (`OPENING_BLOCKS_MS`) count.
- **Shown, three rush runs on 2026-11-30.** All three used the s-12-main setup on `door-a`, were
  loaded and had no quiet gate. Gap in ms:
  - at-once only (19:02Z, swap grew 3.6 GB): p99 232, max 401. The save wait was gone, but the
    new server's login now took 96-283 ms.
  - plus holds 4 (19:29Z, load 63): p99 119, max 153.
  - **plus the wait for opening logins (19:48Z, load 14): p50 47, p99 60, max 65. 6.B PASSES**,
    the rush included. See docs/BORDER.md for the trade.

**Cells, one set, run 2026-11-30 17:59–19:02Z** (`set-a.sh cells 1`, `door-a-st`).
- Setup: steps 1+2 (`--no-felt-first --no-client-sockets`) beside A+B, quiet and busy.
- No quiet gate, under the owner's speed rules: every cell was loaded by another account's
  processes, and the load is recorded.
- Memory free was 57-58%. Swap grew 1.26 GB over the four cells, so they are labelled.

| p99, ms (CPU s, world ms) | quiet 1+2 | quiet A+B | busy 1+2 | busy A+B |
|---|---|---|---|---|
| machine load, 1 min median | 23 | 21 | 77 | **167** |
| movement, kernel receive to sent | 2.75 | **0.75** | 15.5 | 14.95 |
| all messages, kernel receive to sent | 16.3 | **3.6** | 50.0 | 21.9 |
| wait in the door's sockets (measured) | 14.3 | 1.2 | 50.0 | 14.6 |
| up, client datagram kernel receive to sent | 1.45 | 0.75 | 3.35 | 4.95 |
| up, wait in the door's sockets | 0.90 | 0.75 | 1.75 | 4.9 |
| door CPU in the 60 s window | 14.8 | 7.3 | 14.7 | 10.0 |
| time to world, median / max | 53 / 160 | 60 / 117 | 66 / 308 | 67 / 224 |

- **A's bar, movement ≤ 2 ms:** PASS quiet (0.75). FAIL busy (14.95, on a saturated machine,
  10.7 of 12 cores). That cell is rerun once.
- **B's bar, up within 2 ms:** PASS quiet. FAIL busy (4.9).
- **All messages:** better in both pairs (16.3 → 3.6, 50 → 21.9). Quiet beats the design note's
  estimate of about 5 ms.
  **6.C as written (all messages ≤ 2 ms) still FAILS.**
- **No worse than steps 1+2:**
  - Door CPU is better (about half quiet).
  - Time to world is worse quiet (median 53 → 60 ms); max is better.
  - Up, kernel to sent, is worse busy (3.35 → 4.95), in a cell at more than twice the load.
- **Bulk per datagram: 1.44** (55,021 bulk messages in 38,230 datagrams quiet).
  - Worse than the 2.45 measured over all burst traffic before.
  - Bulk averages about 570 bytes, so a datagram could carry about 2.5.
  - Each player's turn in a slice flushes whatever is queued for him. This costs datagrams, not
    delay. Written down as a worse axis.

### Lever C (send threads), bulk packing, and chat across the line (2026-11-30 22:30Z to 23:32Z)

**Why all messages sat at 3.6 ms quiet with A+B.**
- A burst holds about 1,200 bulk messages within 2 ms. At 1.44 per datagram that is about 830
  datagrams to send.
- Each send costs 4–5 µs on the loop, about 3.2 µs of it in the send call. One thread therefore
  needs about 3.5–4 ms per burst.
- **The design note's "about 2.5 per datagram fit" was wrong.** Map chunks run 1027–1041 bytes and
  never share a datagram. From the A+B quiet cell's trace, arrival order fills 1.71 messages per
  datagram at best, and best fit 1.89. Packing alone would have left about 2.7 ms.

**Lever C, built** (`--send-threads N`, default 3; 0 is the old way).
- The loop still frames every datagram, so RakNet's state stays on one thread.
- A flush's datagrams for a client with his own connected socket (lever B) are staged and handed
  to that client's send thread, with the read stamps of the messages they carry.
- The thread makes the send calls and stamps the real send time. The loop records it as
  `down_sent_one` would, so the measurement stays honest.
- Each client always goes to the same thread, felt messages included, so his datagrams leave in
  numbered order. A gap would draw a NAK and a resend from the game's RakNet.
- Closes and on_udp's replies (ACKs, handshakes, resends) still go from the loop.

**Packing, built** (`--no-pack-bulk` turns it off).
- Each bulk batch is sent largest-that-fits first: the next channel-1 message, kept in its order,
  or any unordered one. RakNet fills datagrams in send order (next fit), so the send order sets
  the packing.
- A test pins the order and shows fewer datagrams on a mixed burst. On the real trace this
  simulates to 1.89.

**One set of cells** (22:37–23:31Z, A+B beside A+B+C+packing, `door-a-st`). Every cell had foreign
load, and swap grew 7 GB over the set, so it is labelled.

| p99, ms | quiet A+B | quiet A+B+C | busy A+B | busy A+B+C |
|---|---|---|---|---|
| machine load, 1 min median | 31 | 15 | 81 | 83 |
| all messages, kernel receive to sent | 4.40 | **1.50** | 24.25 | 23.4 |
| movement | 2.85 | 1.10 | 4.15 | 4.35 |
| wait in the door's sockets | 3.35 | 1.10 | 4.7 | 7.45 |
| up, wait in the door's sockets | 1.30 | 0.75 | 3.10 | 2.60 |
| door CPU (s in 60) | 7.2 | 7.6 | 10.05 | **14.1** |
| time to world, median (ms) | 56 | 44 | 69 | 63 |
| bulk messages per datagram | 1.44 | 1.50 | 1.43 | 1.49 |

- **6.C, all messages ≤ 2 ms: PASSES quiet** (1.50, margin +0.5). The quiet A+B cell beside it
  carried twice the load (31 against 15).
- **Busy fails on a saturated machine** (10.7–11.5 of 12 cores busy).
  - Its one rerun (23:32–23:45Z, load 89, 11.3 cores busy): all messages 7.0 ms, movement 5.5, up
    wait 3.25, door CPU 12.4 s.
  - Recorded as a FAIL under saturation, per the speed rules.
- **Door CPU busy is worse** (10.05 → 14.1 s): the send threads add their own work. Written down.
- **Packing reached 1.50, not the ≥ 1.8 set for it.**
  - With the send threads, slices finish quickly and each player's turn holds 1–3 bulk messages
    (largest queue 32, no slice cut short). There is little to pack.
  - **Decision: leave it.** Packing more means holding bulk until a datagram's worth builds up,
    about 1 ms, and that would spend 6.C's 0.5 ms margin. The cost is datagrams, not delay.

**Chat across the line, built and shown working (2026-12-01 05:48Z, FLOOR2 JUDGE OK).**
- Load client r17, chat every 3 s: actors on B at x 7412, observers on A at 7396, control on B at
  7410.
- Per actor, both observers got say 17/17 and 18/18 and general 17/17. Equip, State and clothes
  stayed one for one.
- The first run copied nothing: it learnt the chat ids only after the login, and the servers send
  PlayerJoinChat with the join. The ids are now read in the server read loop, whatever path the
  message then takes.
- Kept in `keep-cross-border-main-floor2chat-20261201T054824Z`. View
  `views/frontdoor-floor2chat-0548Z.png`.
- **PvP across the line is not the door's alone.** A hit goes to the attacker's server, which does
  not hold the victim, so it needs server work.

- The door learns each server's chat ids by type from the PlayerJoinChat (270) it sends its
  clients: int ChatType, short tab, int id.
- A ChatMessageToPlayer (273: int chat id, UTF author, UTF text) from one client's stream (the
  carrier rule) is copied to the clients on the other server, with the chat id rewritten to the
  same type's id there:
  - general to all of them;
  - say within 30 tiles of the author (SayChat's range);
  - shout within 60 (ShoutChat's).
- Whisper, faction, safehouse, radio, admin and server chats are not copied.
- A test pins the id rewrite.

### Hostile input to the door (gate note item 16; 2026-12-01 06:10–06:14Z): test built, PASS

- `tests/hostile.rs` (terminate builds; part of `check.sh`): a live door in terminate mode in front
  of two RakNet backends standing in for the PZ servers. It is fed three stages.
  1. **Garbage:** 48,000 datagrams from 32 ports (×3 at `KNOX_HOSTILE_SCALE=3`). They are random
     bytes, random bytes with RakNet's "valid" bit set, and mutated copies of a real client's own
     handshake and session datagrams.
  2. **Half-open handshakes:** 200 ports send open-connection requests 1 and 2 and stop.
  3. **Eight connected clients that log in, then send hostile traffic:**
     - 1,600 game messages of every PZ type 0–399, each with an empty, cut, random or oversized
       body (up to 3,000 bytes, split by RakNet);
     - Login with a UTF length past the end;
     - PlayerUpdate with NaN, infinite and maximum positions;
     - the PZ header itself cut short;
     - mutated copies of their own session datagrams, sent raw.
- **The check:** after each stage, and every 50 rounds within stage 3, a fresh genuine client
  must connect through the door, log in, and still be connected 1 s later. A panic in the door's
  loop stops its thread, so the next genuine client fails.
- **Result:**
  - PASS on the fixed seed, and on seeds 11, 22 and 33 at three times the volume (144,000 garbage
    datagrams and 4,800 hostile messages each).
  - The door ended each run with 0 open or receive errors and 0 refused.
- **Control:** a mutant door with `.unwrap()` in place of `.unwrap_or_default()` on the Login's
  username fails the test in stage 1. The door's thread panics on a mutated Login frame, and the
  next genuine client cannot connect. The mutant was removed and `engine.rs` restored byte for byte.
- **Found while building it; RakNet's own rules, the same as stock, not door bugs:**
  - **A guid or address already in use is refused with ALREADY_CONNECTED.** A client whose port the
    OS hands out again within the 10 s handshake timeout, or whose guid someone else claimed first,
    is turned away until the old slot expires. Real guids are random 64-bit numbers, so a guid
    cannot be claimed in advance without knowing it.
  - **Slots: at most 1,024 peers, handshakes included, each held up to 10 s** (`ServerConfig`'s
    defaults). A flood of half-open handshakes from 1,024 or more source addresses would turn
    real clients away for 10 s. Stock RakNet has the same kind of limit (its maxConnections).
    Rate-limiting per source address is not built.
- **Not covered:** spoofed source addresses (every test datagram came from a bound loopback
  port), CPU exhaustion by volume, and hostile *servers*.
- **The client's claimed position:** the door reads it to decide a crossing. A client that lies
  about its position can only pick where the border sees it, and the stock server also takes the
  client's position (subject to its own speed anti-cheat), so this is not worse than stock.

### Realwalk4: the real client on the new door (2026-12-01 05:53–06:02Z): PASS

- `sandbox/layers/drive-walk4.sh` ran it end to end on the conductor's yes. It uses `walk-a.sh`
  (realwalk3's settings on `door-a`) and `verify/client.sh` with `walk-across.lua` at world
  tick 1800, for 420 s.
- **The door:** levers A, B and C (54,163 datagrams to the client went through the send threads),
  the rush rules, and the copies of Equip, State, clothes and chat.
- **Walk:** 8 of 8 legs arrived, and all 8 crossings switched. Gaps: 45, 56, 39, 67, 56, 46, 44,
  55 ms (realwalk3: median 47, max 62).
- **Body check:** at every west stand, the watchers' copied updates match realwalk3 one for one.
- **The client:** 2 "player is not found" lines (realwalk3: 7), 0 failed checks in its own judge,
  joined in 41 s.
- Kept in `keep-cross-border-main-realwalk4-20261201T060217Z`. View
  `views/frontdoor-realwalk4-0602Z.png`.

### The control socket, owner-only (checklist F4, decision 34; 2026-11-30 02:30Z to 02:50Z)

The control commands move, detach and abort any player, so anyone who could reach the old UDP
port controlled the cluster. **Built:**
- **`--control <path>`, the form to use, is a Unix stream socket**: one command per
  connection, the whole reply, then the end of the stream.
  - `Door::start` refuses unless the socket's folder belongs to the user the door runs as, and
    gives group and others no access (`chmod 700`).
  - The socket itself is set to 0600.
  - A stale socket at the path from an earlier run is replaced. Anything else there is refused
    and left alone.
  - The door removes the socket on `stop`. On a kill it stays, and the next start replaces it.
- **`--control-udp <addr>` is opt-in**, for tools that cannot use a Unix socket. Any address
  that is not loopback is refused. The old `--control HOST:PORT` is refused with a message naming
  `--control-udp`.
- The control socket is bound before any thread starts, so a refusal leaves nothing running.
- **The harness uses it.** `layers.sh` cross mode gives the door `sandbox/layers/cross/ctl/door.sock`
  in a mode-700 folder. `KNOX_LAYERS_CTL_UDP=1` keeps the old port. `ctl()` and
  `tools/cross-handoff.py --ctl` take either a socket path or a port.

**Tested:**
- `tests/control.rs`, 4 tests:
  - it answers on the socket, the socket is 0600, two connections at once each get their own
    reply, and `stop` removes the socket;
  - folders at modes 755, 750, 701 and 770 are refused, with nothing made at the path;
  - a stale socket is replaced, and a plain file at the path is refused and left as it was;
  - UDP on 0.0.0.0 is refused, and on 127.0.0.1 it is accepted.
- The release binary by hand: each refusal message as above, `srw-------`, and answers through
  layers.sh's `ctl()` and the helper's `ctl_client`.
- **A border run over the socket** (`keep-cross-border-main-f4party-20261130T024530Z`, three party
  waves of 8): **BORDER PASSED**, 24 of 24 switched, the helper's 24 crossings ok, 0 failed.
  Gap p50 50, p90 58, max 67 ms; party run 8a, on UDP, was 47 / 54 / 67.

Not done: the folders above the socket's own are not checked. A Unix socket does not exist on
Windows: there the door refuses `--control <path>`, and only `--control-udp` works.

### The order of work proposed

1. A Knox server mod on each region server: a border check per player each second; on a
   crossing, save the player, hand the row to the next server, send `route`, and tell the client.
2. The Knox client mod: on that message, `disconnect` and `serverConnect` to the same door
   address. Measure the gap the player sees.
3. One real game client crossing once, with the owner.
