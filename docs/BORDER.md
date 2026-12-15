# BORDER: two regions split by one line (C2, decision 26)

**Status:** knox-frontdoor's design note, 2026-11-29 19:05Z, updated 22:30Z. **Step 2's proof with
the load client passed (run 5, 21:53Z) with both controls held; the results are at the end.** The
real client has not walked across yet. The sitting for it is prepared but not run (22:50Z):
the commands, the walk file and the pass lines are in `NOTE-frontdoor-real-walk-sitting.md` in the
conductor's folder. It waits on a `pz-live` switch that runs Lua in the world. knox-server reviewed the design: "the
design is right". Their review, `NOTE-knox-server-review-BORDER.md` in the conductor's notes folder,
added open 11, the two connections per border player and the strip's arithmetic, all below. This note
covers what the door does at a border and what lives on one server only. It solves none of the
open items; it names them.

## The test border

View: `views/frontdoor-border-plan-1915Z.png` (in the conductor's notes folder). It shows the line,
the bands, the strip, the keepers' loaded area and the walkers' circles, drawn by
`crates/knox-frontdoor/tools/border-plan-view.py`.

- **Servers:** A (backend 0) and B (backend 1). Both start from one copied save (decision 14).
- **The line:** the vertical line **x = 7400**, 3.5 tiles east of the test spawn
  (7396.5, 6017.5). A owns x < 7400 and B owns x >= 7400.
- **What the door reads:** the client's own PlayerUpdate (13 reliable, 14 unreliable). The body
  is `i16 id, u8 type, f32 x, f32 y, f32 z`, read with the load client's `recv::player_update`.
  No server work is needed (decision 11).

## When the door prepares and when it switches

The numbers below are for a player on A walking east; a player on B walking west is the mirror
image. X is the line.

```
   A's side                               X                              B's side
 ----------|---------------|-----------|--|--|------------------------------------
        X-10            X-6            X-3   X+3
        cancel          prepare           switch
        B's login       B's login         (x > X+3)
        (x < X-10)      (x > X-6)
```

| state of a player on A | event | what the door does |
|---|---|---|
| relaying on A | x > X - 6 | **prepare** on B: Login and LoginQueueRequest, held at the queue (63 ms to the hold, 18:44Z) |
| prepared on B | x > X + 3 | **cross**: the hand-off helper snapshots A's row, `detach-next`, waits for A's save, copies the row to B, then `go`; the door switches at B's ConnectedPlayer |
| prepared on B | x < X - 10 | **cancel**: the door closes B's held login |
| crossing under way | anything | the crossing **runs to the end**: once A has let go, A's row is the newest and B gets it |
| just switched | anything | **no new crossing for 2 s** |

**Why these numbers:**

- **Pacing the line:** a player who stays within ±3 tiles of the line never switches. One who
  paces across ±3 switches at most once every 2 s and logs into B at most once every two trips
  (the prepare band is 4 tiles of hysteresis).
- **Turning back after the prepare and before the cross:** he stays on A, and B's login is held
  until he goes back past X - 10.
- **Turning back after the cross started:** he lands on B while still within 3 tiles of the
  line, and is crossed back at x < X - 3 at the earliest 2 s later.
- **The prepare distance:** 6 tiles covers the 63 ms to the hold at any speed on foot (sprint is
  well under 10 tiles a second). A vehicle at 100 km/h covers 1.8 tiles in 63 ms. Vehicles are
  open (below).
- **If anything fails after A let go** (the copy, B refusing, a timeout): the door logs the
  player back in on A. A holds the newest row because it just saved it, so nothing rolls back.
- **The client's messages between the detach and the switch** (60-150 ms) are kept and sent to B
  after the switch, not dropped. Join 2 dropped one VehicleRequest there.

## The far side's strip

- **Per crossing:** the gap is 61 ms when B already holds the area and 163 ms when it is cold.
  124 ms of the 163 is B loading the area at PlayerConnect (load client, 18:30Z).
- **How wide:** a client holds 13 × 13 chunks of 8 tiles, centred on the player's chunk. That
  reaches at most 6 × 8 + 8 = 56 tiles from him (knox-server's arithmetic).
  - At the switch the player is at most 3 tiles past the line.
  - So the server he arrives on must be able to serve everything within 56 + 3 = 59, about 60,
    tiles of the line on both sides.
  - Each server therefore holds its own side plus a 60-tile strip of the neighbour's side, and
    the strip is 120 tiles wide.
- **Until knox-server loads on prepare:** keepers stand at the line on each server to keep it
  warm. Load-client keepers stand at the spawn, 3.5 tiles from the line, and their 13 × 13 chunks
  cover the strip where the walkers cross.

## What lives on one server only, and what the player sees at the line

| thing | where it lives | what the player sees when crossing |
|---|---|---|
| **zombies and their positions** | each server simulates its own copy of every zombie from the copied save; the copies drift apart | the ~24 zombies near him, which his client simulates for its server (ZombieList), are swapped for the other server's 24. A zombie at his door vanishes at the switch (forget on) and B's copy is wherever B has it: 15 tiles off in join 2 (18:44Z). A zombie chasing him stops at the line |
| **zombie ids** | per server: 24123 on A was 19126 on B | nothing, with the forget (the door deletes every id at the switch) |
| **vehicles moved after the copy** | the server that moved it | a car parked on A since the copy jumps to B's position, or vanishes, when he crosses |
| **vehicles made after the copy** | one server | not on the other side. His client asks the new server for an id it does not know (VehicleRequest) |
| **the vehicle he is sitting in** | the server he is on | not decided (open 4) |
| **items on the ground, doors, barricades, fires, bodies, crops, rain barrels (global objects) changed after the copy** | the server where it happened | until his client reloads that chunk, he still sees what the old server sent him, then the new server's version. An item he drops at X - 1 on A is not there on B |
| **another player on the other side of the line** | that player's server | with the door's mirror (open 7, step 1, 2026-11-30): his body and movement, within 60 tiles (failed with the real client in run 1, fixed 04:38Z; PASSED with the real client in run 1b, 04:43Z). Still missing: held items and animations, collision, chat, voice, PvP. Without the mirror: invisible, even at 1 tile |
| **a sound** (gunshot, alarm) | the server it was made on | zombies across the line do not hear it |
| **weather and time** | each server's own clock and climate | rain may stop at the line; the clocks can drift |
| **the player himself** (body, inventory, skills, stats, position) | his networkPlayers row; the helper copies it at each crossing | nothing: the same character on the other side (the row copy, decisions 14 and 17) |
| **his online id** | the slot the door names to every server (`KNOX_FERRIC_DOOR_SLOT`, open 1, built) | nothing: the same id on both sides (run 5: 643 logins, every one given the named slot) |
| **his connections** | a player within 10 tiles of the line holds a session on his server and a held login on the other | nothing; but each such player takes two slots: MaxPlayers and CONN_CAP must count him twice (knox-server's review). Right after a switch at X+3 he is inside the mirror prepare band, so he holds the login on the server he left until he is 10 tiles in |

## Decided

- **One world, copied to every region server (decision 14).**
- **The door starts the crossing** from the client's position (decision 11): it prepares and
  switches by the table above. The hand-off helper does the SQLite part (snapshot,
  `detach-next`, wait for the save, copy the row, `go`), as in every crossing so far. One helper
  process serves all crossings, one thread per crossing.
- **The bands:** prepare at 6 tiles, cancel at 10, switch at 3 past the line, at most one switch
  per 2 s per player.
- **After a failure once A let go**, the door logs the player back in on A.
- **The client's messages in the gap** are kept for B.
- **The zombie forget at every switch**, shown against its control (18:55Z).
- **Until load on prepare exists**, keepers keep each side's strip warm.
- **A returning player logs in where he left.** The door keeps username → last server (not
  built yet: every test player starts on A).

## Open (named, not solved here)

1. **Player slots and online ids: CLOSED by option (a)** (knox-server's pin `05d5333a`; run 5:
   336 crossings in any order, 0 refusals). The record of the question:
   - A server gives a player a slot at Login: `LoginPacket.processServer` calls
     `GameServer.receiveClientConnect`, which calls `getFreeSlot()`, the lowest free slot. The
     online id is the slot × 4.
   - The door's prepare sends the Login, so B fixes the slot when the player enters the prepare
     band. With 20 walkers crossing in their own order, B's slots will not match A's, and the
     door refuses those switches. The door would send them back to A, so it is not a kick, but it
     is not a crossing either.
   - **Option (a), recommended, and taken by knox-server in their review:** a server gives the slot the
     door names for that username, from a file.
     - Switches: `KNOX_FERRIC_DOOR_SLOT=1` and `KNOX_FERRIC_DOOR_SLOT_DIR=<dir>`.
     - The door writes `<dir>/<lowercase hex of the UTF-8 username>` holding the decimal slot
       before it sends any Login.
     - A valid, free slot n gets n. Anything else gets the stock lowest free slot, counted, and
       the door's id check refuses that switch.
     - A file, not a question to the door: `receiveClientConnect` runs on the server thread.
   - **Option (b), the MMO.md route:** the door remaps the player's own id in every packet type
     that carries it, both ways.
   - Runs 2 and 3 kept slots in step with a test arrangement (below); runs 4 and 5 did not need it.
2. **Load on prepare.** B loads the area at prepare rather than at PlayerConnect. This is
   knox-server's work; keepers stand in until then.
3. **Who simulates the strip.** Both servers hold the 120-tile strip. Do both simulate its
   zombies and objects, or does one own each chunk and the other only serve it?
4. **The vehicle he sits in at the line.** Options: no switch while seated, with A serving him on
   past the line; or the vehicle handed over with him. Also vehicles moved or made after the copy.
5. **Zombies across the line.** Either stock zombies handed over at the line, or Knox's own
   zombies with cluster-wide ids and positions (B2).
6. **Objects, items and global objects changed after the copy:** who owns a chunk, and how a
   change reaches the other server.
7. **Players on both sides seeing and hearing each other** (bodies, chat, voice: knox-voip).
   **Step 1 BUILT and measured (2026-11-30 01:05Z): bodies and movement, by the door.** The
   door makes the cluster's player list one list (the design below). It is on with a border,
   off with `--border-no-mirror` (`KNOX_LAYERS_BORDER_MIRROR=0`).

   Paired runs: run 5's setup, the same build, one run each, machine load 39 and 35. View:
   `views/frontdoor-mirror-0105Z.png`.

   | | mirror off (01:01Z) | mirror on (00:48Z) | one server (22:25Z) |
   |---|---|---|---|
   | other players' updates per player (median) | 14,518 | **24,078** | 24,044 |
   | border verdict | BORDER PASSED | BORDER PASSED | |
   | crossing gap p99 / max | 105 / 142 ms | 89 / 102 ms | |
   | door CPU, 180 s | 53.4 s | 59.0 s (+10%) | |
   | decode errors | 0 | 0 | 0 |

   - Not exercised: the door sending a description. Every player joined on A, so every client
     already had every description: 0 were sent. What was exercised is holding back 17,783
     repeated descriptions and timeouts at crossings, with 0 decode errors.
   - Not in step 1: held items and animation variables (Equip, VariableSync), PvP, chat and voice.
   - **Step 1 FAILED its first real-client check (run 1 of the sitting, 2026-11-30 04:27Z);
     fixed 04:38Z, NOT RE-RUN.** The walk itself passed (BORDER PASSED, 12 of 12 switched), but
     the 4 watchers standing on B were not shown correctly to the client on A. The client logged
     2,329 "player is not found" errors, about 32 a second while on B and none on A. Two bugs:
     - **The copy named the wrong player.** A client writes its own player in a PlayerUpdate as
       its local index, 0 (`ConnectionPlayer.set`, client branch `getIndex()`). The server
       replaces that with the online id when it relays (`ConnectionPlayer.parse`, server branch,
       then `write`). The door copied the client's bytes as they were, so the client on A moved
       whoever had online id 0 (A's keeper) and never the watchers. Unheard from, the watchers
       were dropped by the client. Load clients do not check ids, so the dry run could not show it.
       Fix: the copy carries the owner's online id (`as_relayed`).
     - **The door held what the client asked for.** On B the client sent 1,161 PlayerDataRequests
       (15) for the dropped watchers. B answered each with a description, plus Equip and
       Injuries. The door held the descriptions back (1,185), because its list said the client
       had them. Equip and Injuries for a player the client did not have were the errors. Fix: a
       PlayerDataRequest takes that player off the client's list, so the answer goes down
       (counted as "asked for again by their client" in the door delay line).
     - Also seen: both keepers had online id 0. They join their servers directly, outside the
       door's slots. This is an artifact of the harness, not something a cluster behind the door
       would see.
     - What re-checks it: run 1 again with the real client. The pass is no "player is not found"
       line, plus the watchers in the capture.
     - **Run 1 again, 04:43Z (`keep-cross-border-main-realwalk2-20261130T045101Z`), the door's
       side:** BORDER PASSED, 12 of 12 switched, gap 43 to 59 ms. The client sent 0
       PlayerDataRequests (run 1: 1,161). The door held back 82 descriptions, the ordinary repeats
       at crossings (run 1: 1,185). 6,947 updates were copied. View:
       `views/frontdoor-realwalk-fix-0455Z.png`.
     - **Run 1 on the shipped steps 1+2 build, 13:08Z (`keep-cross-border-main-realwalk3-20261130T131506Z`),
       the door's side:** BORDER PASSED. 12 of 12 switched; knoxac crossed 8 times. Gap 42 to 62 ms
       (p99 62), within 6.B. 0 copies naming another player (6,914 copied); 0 helper failures. The
       door's down delay per message: p99 1.45 ms, max 2.4 (realwalk2: 5.75, max 152.4). The
       game client's java was above 2 cores for 247 of 375 s, in both walks alike. View:
       `views/frontdoor-realwalk3-1315Z.png`.
       - knoxac's own 8 crossings: gap median 47, max 62 ms (realwalk2: 46.5 / 59).
       - **Body check from the door's trace: PASS.** At each of the 5 west stands (knoxac on A),
         the mirror copied every watcher's movement to his client, about 4 a second from each of
         the four: 94-96 per watcher in the 30 s stand, 55-56 in each 14 s stand. The client's
         shots do not frame the watchers (in realwalk2's framing too), so the verdict is the
         trace's. realwalk2's door did not trace each copy, so its stands cannot be split this
         way.
       - The client (the conductor's): 8 of 8 legs, CLIENT OK. One connection and one login in
         connections.txt, one loading screen, 7 "player is not found" all at join, as in
         realwalk2.
     - **The client's side (the conductor, 04:58Z): the body check PASSES.** 8 of 8 legs. The
       console had 7 "player is not found" lines, all at join and before the walk (run 1:
       2,329). The capture at 04:46:22 shows the client on A at x = 7396 to 7398 with all four
       watchers standing on B. They are visible within about 12 tiles at the default zoom, not
       from x = 7388.
     - knoxac's own crossings, apart from the watchers' (gap, ms): run 1 min 38, median 42, max
       50; run 1b min 43, median 46.5, max 59.
   - **Step 2, held items, clothes and animations: designed 01:20Z, NOT BUILT.** From the jar:
     - HumanVisual (16), SyncClothing (17) and SyncVisuals (18) go to every other client, and
       VariableSync (26) to clients in range. Each is written from fields exactly as it is read,
       so the owner's own message could be copied across as movement is.
     - Equip (19) is **not** symmetric: the client sends an item reference, and the server writes
       the whole item. The door would have to forward the server's copy, seen in any of that
       server's clients' streams. A lone player's equip would then reach no one.
     - **Why not built:** nothing here can exercise it. The load client sends none of these
       messages, and only one real client may run at a time. A wrong Equip could throw in a real
       client, so it stays out until something can send these messages.
     - What would unblock it: either the load client learning to send VariableSync and Equip
       (its owner's lane), or two real clients.
     - **Update, 2026-11-30 02:35Z (rust-load-client's reading of the 42.22.2 jar, via the
       conductor):**
       - VariableSync is sent only for variables added by `addVariableToSyncList`, whose one
         caller is the animation debug monitor: 0 a second in ordinary play. **Dropped from
         step 2**; it passes through as now.
       - Equip from a client is `i16 0, i32 primary item id, i32 secondary item id`. The server
         looks the ids up in its own copy of the inventory and sends the other clients the whole
         item. The door holds no inventory, so it cannot make that message itself. The design
         stays as above: copy the server's own output, seen going to any of that server's
         clients, to the players on the other server who know the owner. Two cases still leave a
         gap:
         - A player alone on his server: nobody there receives his Equip, so there is nothing to
           copy.
         - A player who joins through the door: he gets each player's Equip in the stock join
           (`sendPlayerConnected`), but only from his own server's players.
       - The load client is gaining `--equip-every-s` (bare hands and none, in turn), so step 2
         can be exercised.
       - Clothes and animations: what carries them in vanilla is not settled. Animations likely
         ride PlayerUpdate 13/14, which step 1 already copies. A capture sitting with the real
         client (equip, dress, walk, run, sit) comes first, and step 2 follows what it shows.
     - **Update, 2026-11-30 04:50Z: the capture sitting (rust-load-client,
       `NOTE-loadclient-sitting-findings.md` on the conductor's board).** NOT BUILT.
       - Every action (equip, unequip, undress, dress, sit) goes up as NetTimedAction (122). The
         server runs it and never forwards it. About 1 s later it sends the other clients the
         result: Equip (19) with the item, or SyncClothing (17) and SyncVisuals (18). The client
         never sends 17 or 18. State (87) goes with every action and every movement change, and
         is forwarded byte for byte.
       - So step 2 copies 19, 17, 18 and 87 as a server sends them to its own clients, to
         clients on the other server in range that know the owner. It does not need to read 122.
       - Where the owner's online id sits in the body (after the type, big-endian):
         19, 17 and 18 server-to-client, an i16 at 0 (`ConnectionPlayer`; the client's own Equip
         has its local index 0 there, as PlayerUpdate does); 87, an i16 at 12 (after x, y, z
         floats), the same both ways. These were checked on the sitting's bytes, but with only
         one sender in that capture.
       - Load clients for it, in this order: State on walk start and end; Equip of a real item;
         clothes. The last two need the load client to learn its item ids from the server.
   - NOT RUN: the real client seeing a body across the line.

   The design, as built: The rule under section 6 is that a loss a player would notice must be solved before
   the door can pass. What the stock 42.22.2 server does, read with `javap`:
   - **A player's description goes to everyone.** When a player enters the world,
     `GameServer.receivePlayerConnect` sends his description (ConnectedPlayer 7, the "other"
     form, and ExtraInfo 222) to every connection, at any distance. It sends the newcomer every
     living player's description, with their custom variables, network state and injuries. So a
     client knows every player on its server; only movement depends on distance.
   - **Movement goes to those in range, as the owner wrote it.** `PlayerPacket.processServer`
     parses a player's update (13/14) and writes the same fields out, to every fully connected
     client that `isRelevantTo(x, y)`: the client's loaded chunk area, about 56 to 64 tiles.
   - **Ids already line up.** Since open 1, a player's online id is the same on every server, so
     no remapping is needed.

   What the door would do:
   1. **One player list.**
      - The door keeps, per server, the last description bundle it saw for each online id (7,
        222, and what follows them). Any client of that server receives it, so the door sees it
        in a down stream.
      - It sends every client the bundles of the players on the other servers.
      - It keeps a per-client set of ids the client knows. It never sends a description the
        client already has, and never a PlayerTimeout (105) for a player who is still in the
        cluster.
      - So a crossing changes nothing in anyone's player list. Today the old server's timeout
        and the new server's join, both sent to every client, make the crosser vanish and appear.
   2. **Movement across the line.** A player's own update (13/14, as his client sends it) goes
      to every client on another server whose position is within 60 tiles of his, with the
      same reliability.
   3. Not in this step:
      - hits between players (PvP) across the line;
      - chat (a server's chat reaches its own players);
      - voice (knox-voip).
      Each is a message the door could pass the same way, once (1) and (2) hold.

   Must be shown before it counts:
   - the client accepts a description and updates for a player its own server does not have;
   - nothing doubles at a crossing (no second body, no flicker);
   - the load client's "other players' updates per player" in a border run comes back to the
     one-server figure, 24,044 (run 5: 14,480; section 6's worse list), with 0 decode errors;
   - the real client sees a load-client player's body walk across the line (the sitting).
8. **The row hand-off with many players on A.**
   - The helper detects the save by polling SQLite. A periodic save of the same player landing
     between the helper's snapshot and the detach would be copied as if it were the disconnect
     save (at most a few hundred ms old).
   - A per-player "saved" signal from knox-ferric would make the hand-off exact.
   - Found on the way and fixed: the stock save leaves a read open on players.db, which blocked
     every copy into a server its players had left (run 3). knox-ferric now commits after each
     save, and the helper's copy never waits holding a lock (`docs/FRONTDOOR.md`).
9. **How long B keeps a held login.** The stock login queue times out only when its option is
   on. Measured in step 2: no server closed a held login in any run (runs 2 and 3 held one per
   player for 3 minutes).
10. **The real client's PlayerUpdate rate while walking.** The door's triggers depend on it;
    measured when the real client walks across.
11. **A cluster-wide slot caps the cluster** (knox-server's review).
    - Every slot must be below `getMaxConnections()` on every server, so the whole cluster holds at
      most CONN_CAP - 1 = 1,023 players today.
    - The online id is a short (slot × 4, plus up to 3), so the scheme tops out at 8,191 slots.
    - Beyond that, either every server raises CONN_CAP (the cost at 8,192 connections is
      unmeasured), or slots are unique only among servers that share a border, which is door
      logic.

## Step 2's proof, as planned (load client)

- **Walkers:**
  - The load client's circle path (radius 24, through the spawn, 6 tiles a second, an update every
    250 ms). 22 of the first 24 circles reach 3 tiles past the line on both sides, and every
    crossing is inside the keepers' area.
  - About 15 crossings each in the 180 s the border is on.
  - **Pacers:** 12 load clients on 6-tile lines out from the spawn and back. With the bands, none
    gets 3 tiles past the line; with hysteresis off, those heading east flap.
  - Keepers at the spawn on each server.
- **Judged per crossing:** no kick, the gap across the switch (as a distribution), the online id
  kept, no "made a new one".
- **Judged at the end:** each player's row, in the players.db of the server the door last had it
  on, within 3 tiles of its last position.
- **Controls:** the line moved out of reach, so nobody crosses; and hysteresis off, so a pacer
  flaps.
- **Until open 1 is closed, slots are kept in step by a test arrangement on stock servers**, and
  the result says so. Because a server gives the lowest free slot, each walker keeps its slot
  occupied on both servers.
  - The door enables the border only after every walker is in on A. It then prepares each walker
    on B in A's slot order, one login at a time, after the keepers, who hold the same slots on
    both servers.
  - There is no cancel band: a walker always holds a login on the server it is not on.
  - Right after each switch, the door logs the walker back in (held) on the server it left, so
    that server's only free slot is the one just freed.
  - Crossings from one server run one at a time, each until its re-login is held.
  - This holds two logins per player near a border, which is fine for a test with two servers
    and not a design for a cluster. It is also open 9's measurement: held logins for minutes.
- **After the slot fix**, the same run with the prepare and cancel bands as designed and crossings
  in free order is the fix's test. Its control is the same run before the fix: refusals, each
  ending with the player back on A.

## Step 2's proof, as run (2026-11-29)

All with the load client (r9), 24 walkers and 12 pacers, the border on for 180 s, the kept world
`sandbox/layers/world-border`, keepers on. Runs 4 onward use knox-server's pin `05d5333a`: the
server-side slot, and the commit after each save. The full account is in `docs/FRONTDOOR.md`.

| run | setup | crossings switched | gap p50 / p90 / max | verdict |
|---|---|---|---|---|
| 5 (21:53Z) | the bands as designed, slots from the server, crossings in any order | 336 of 336 | 45 / 55 / 153 ms | **BORDER PASSED**: 0 kicks, 0 refusals, end rows 36 of 36, 0 server saves lost, 0 pacer crossings |
| 6 (2026-11-30 00:28Z) | run 5's setup on the new build: client messages sent at once, a 250 µs period (FRONTDOOR.md, "The client-to-server tail") | 336 of 336 | 44 / 58 / 255 ms (all); the 325 after the opening rush: p99 75, max 127 | **BORDER PASSED**: as run 5. The 11 crossings of the opening rush, at the moment the border is turned on, were slower (max 255 against 153); code and machine load are not separated |
| party 8a, 8b (2026-11-30 01:19Z, 01:24Z) | `KNOX_LAYERS_BORDER_PARTY=8`: three parties of 8 new players walk from the spawn across the line side by side, each party within about a second; the border on before they join; mirror on | 24 of 24, and 24 of 24 | 47 / 54 / 67 ms and 42 / 52 / 58 ms (p99 64 and 58) | **BORDER PASSED** both. Client logs checked by hand with the judge's rule: 24 each, one connect each, 0 kicks. Machine load 13 and 6.6 |
| control: out of reach (22:03Z) | the line at x = 7500 | 0 of 0 | none | **CONTROL HELD**: nobody crossed |
| control: no hysteresis (22:17Z) | hysteresis 0, dwell 0 | 877 of 877 | 43 / 53 / 170 ms | **CONTROL HELD**: three pacers flapped 180 to 181 times each (0 in run 5) |


**Floor 2, held items, clothes and animations across the line: shown working (2026-11-30
17:59Z, FLOOR2 JUDGE OK).**
- Players on A see what players on B beside the actors see, one for one: Equip, State,
  SyncClothing and SyncVisuals, through the door's mirror (docs/FRONTDOOR.md, the levers
  section).
- **Not covered:** a player alone on his server. The server sends his Equip to no one, so the
  door has nothing to copy.
- **Chat across the line: shown working (2026-12-01 05:48Z, FLOOR2 JUDGE OK).**
  - General goes to all, say within 30 tiles of the author, shout within 60. The door rewrites
    the chat id to the other server's id for the same type.
  - Not copied: whisper, faction, safehouse, radio, admin, server.
- **PvP across the line: needs the servers.** The attacker's server does not hold the victim.

**The rush, found (2026-11-30, from run s-12-main at 10:26Z) and fixed (shown 19:55Z).**
- When the border is turned on under players who already stand past the line, all of them cross
  within about 40 ms. In s-12-main that was 11 players.
- The hand-off helper runs them side by side. Server A, though, writes the leaving players'
  saves one after another, about 12 ms apart, so the helper's "saved" times run 28, 58, 72, 89,
  ... 182 ms.
- Each player's gap runs from his detach to his switch, so the last ones waited behind the
  others' saves:
  - rush gaps of 49 to 122 ms;
  - ordinary crossings alone are 30 to 45 ms to saved.
- **The fix, `--border-at-once 1` in the door:** at most one crossing per server between the
  `cross` and its `go`. The rest stay on the server they are on, fully served, until their turn,
  deepest past the line first.
- **Shown: 6.B PASSES with the rush (2026-11-30 19:55Z).**
  - The three door rules: at once 1; held logins 4 at a time, deepest first; a crossing waits for
    the target's opening logins.
  - Result: 113 of 113 switched; gap p50 47, p99 60, max 65 ms.
  - The rush's 11 crossings went one after another in 0.7 s. Each player was served on his old
    server meanwhile: longest silence 42 ms, movement throughout.
  - The trade: passing the line to go now takes up to 740 ms (224 before).
  - View `views/frontdoor-rush-1955Z.png`. The runs before it are in docs/FRONTDOOR.md.
- **Bar as written for its run (`sandbox/layers/set-rush.sh`, the s-12-main setup on `door-a`):**
  - gap p99 ≤ 88 ms and max ≤ 172 ms over all crossings, the opening rush included;
  - every crossing still switched.
  - The cost, written down: the rush's last player now reaches B later (about 11 × 30-50 ms after
    the border goes on) while still served by A.

- **Views:** `views/frontdoor-border-main5-2153Z.png`, `frontdoor-border-out-2203Z.png` and
  `frontdoor-border-nohyst-2217Z.png`, in the conductor's notes folder.
- **Earlier runs:** runs 2 and 3 did not pass, and run 4 passed every check but the end rows,
  which were not checked.
- **NOT RUN:** the real client walking across; a vehicle at the line; anything else on the open
  list above.

## Realwalk4: the real client on the finished door (2026-12-01 05:53–06:02Z): PASS

- **The door:** `door-a` with levers A, B and C, the rush rules, and the copies of Equip, State,
  clothes and chat.
- **Result:** 8 of 8 legs arrived and all 8 crossings switched. Gaps were 39–67 ms (median
  50.5; realwalk3: 47, max 62). The watchers' copied updates match realwalk3 one for one.
- **The client:** 2 "player is not found" lines (realwalk3: 7), and none of its own checks
  failed.
- **The long gaps:** the door's 2.9 s and 5.8 s "max server-to-client gap" lines for `knoxac`
  come from the join (t = 29.9 s, before the walk starts at world tick 1800). Realwalk3 has the
  same lines, so they are not crossings.
- Details are in FRONTDOOR.md. View: `views/frontdoor-realwalk4-0602Z.png`.
