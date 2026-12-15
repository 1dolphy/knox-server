//! knox-loadclient: many fake Project Zomboid 42.22.2 players from one process. See README.md.
//!
//!   knox-loadclient run --server 127.0.0.1:27421 --clients 300 --seconds 300 [options]
//!   knox-loadclient mock-server --listen 127.0.0.1:37421 [--seconds N]
//!   knox-loadclient raknet-check --server 127.0.0.1:37421

use knox_loadclient::alloc::{self, Counting};
use knox_loadclient::player::{self, Path, Phase, Player, PlayerConfig, ZombieMode, PHASES, PHASE_NAMES};
use knox_loadclient::pz::mock::MockPzServer;
use knox_loadclient::raknet::client::{Event, RakClient};
use knox_loadclient::raknet::Reliability;
use knox_loadclient::runner::{run_worker, Clock, Shared, Slot, WorkerConfig};
use knox_loadclient::sys;
use knox_loadclient::wire::hex;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOC: Counting = Counting;

const USAGE: &str = "\
usage:
  knox-loadclient run --server HOST:PORT[,HOST:PORT...] --clients N [options]
                           with several servers (for example several front door ports),
                           client k goes to server (k - 1) mod the count
      --seconds S          run time after the first join starts (default 120)
      --layout L           server | town | spread (default server). The layout is the spawn
                           each player asks for; a plain \"user\" role cannot teleport, so the
                           server's own spawn is used then (as the game's load tester does)
      --join-ms MS         gap between joins (default 150)
      --threads T          worker threads (default 4)
      --path P             circle | line | still (default circle)
      --radius R           circle radius / line length in tiles (default 12)
      --speed V            walking speed, tiles/s (default 1.944 = 7 km/h; server kicks > 20)
      --update-ms MS       PlayerUpdate period (default 600: the game's load tester's rate,
                           measured in real-server capture 1)
      --zombies M          echo | off (default echo: send owned zombies back every 100 ms)
      --log-dir DIR        one log per client, DIR/fake-<n>.log, in the load tester's format
                           (the lines ~/Knox Server/mmo_probe.sh greps)
      --name-prefix P      usernames P1, P2, ... (default Knox)
      --first-id K         first client number (default 1)
      --version V          client version sent in Login (default 42.22.2)
      --report-s S         progress line period (default 10)
      --max-heap-mb M      abort if the heap passes M MiB (default 1024; every subcommand)
      --witness N          the first N clients are witnesses: they stand still and hash every
                           chunk as received (compressed) into DIR/witness-<n>.txt (needs
                           --log-dir); for the rewind session's checks
      --witness-every-s S  a witness downloads its whole area again S seconds after the
                           previous download completed (default 0: once)
      --voice on|off       on: every client opens a RakVoice channel once in the world, sends
                           its SyncRadioData every 3.01 s with range 100, counts the voice it
                           receives by talker and, with --log-dir, logs every SyncRadioData
                           relayed to it in DIR/radio-<n>.txt and its voice per second
                           in DIR/voice-<n>.txt; voice_rx / voice_tx /
                           voice_player lines at the end (default off: the load tester's way)
      --radio-log K        with --voice on and --log-dir, only the first K clients write
                           radio-<n>.txt (default 16: at 500 players the relayed tables are
                           about 80,000 lines a second; 0 writes none)
      --talkers N          with --voice on, the first N clients also talk: two voice packets
                           (7-byte header + 60 bytes, not valid Opus) every 20 ms
      --talk-frames FILE   talkers send these frames instead (a real encoder's, one in hex a
                           line, from `voice-frames`), in turn, repeating; talker k starts
                           k/N of the way through, so N talkers are not in step
      --talk-from-s A      a talker talks from A s after reaching the world (default 0)
      --talk-to-s B        ... until B s after (default: to the end)
      --talk-bursts ON:OFF[:JITTER]
                           talkers talk in bursts: ON ms of packets, then OFF ms of none at all,
                           each length drawn within ±JITTER ms (seeded per talker by
                           --burst-seed S, default 1); the sequence goes on +1 a packet over the
                           silences, the frames where they stopped; a line `voice_burst talker=
                           n= seq=<first> t=<start, unix ms> packets=` a burst at the end
      --talk-on-arrival    count A and B from arriving at the --at/--crowd tile instead: a
                           talker is silent while it walks
      --radio N=F:R[;N=F:R...]
                           with --voice on, client N (this run's N-th, as in --at) carries a radio on frequency F (not 0, the
                           players' own entry) with range R tiles: one more SyncRadioData entry
                           (F, R, x, y) after its own, at its position; repeat N for more radios
      --walk-states        send State (87) when a player starts and stops walking, as the real
                           client does (PlayerMovementState entered; left, then IdleState
                           entered); a `states` line a player at the end (default off)
      --stop-go W:S        every path walks W s, then stands S s, again and again (so walks
                           start and stop; default: walk without stopping)
      --acks MODE          held (default): ACKs held 10 ms after the first datagram they cover,
                           then one run of ranges, as the game's own libRakNet holds them;
                           per-datagram (also --ack-per-datagram): every datagram ACKed at once
                           (r11 and before); world: at once until in the world, then held (the
                           login exchange waits on ACKs: held, it took twice as long)
      --equip-every-s S    every S s each player changes what it holds, as the game's Equip (19):
                           its primary hand toggles between its bare hands (the item id the
                           server gave it at the join) and none (-1); an `equip` line a player
                           at the end, with the Equip it received about others (default 0: off)
      --equip-item-every-s S
                           every S s each player runs a timed action on an item its inventory
                           holds (the ids from the server's CreatePlayer reply), as the real
                           client does: NetTimedAction ISEquipWeaponAction into the primary
                           hand, then ISUnequipAction, item after item; when the server says
                           Done, the client's own Equip (19). An `items` and an `equip` line a
                           player at the end. Not with --equip-every-s (default 0: off)
      --dressed            create each character in the real client's outfit (the sitting's 5
                           worn items: belt, polo shirt, long socks, shoes, denim trousers)
      --clothes-every-s S  with --dressed, every S s take a worn item off (ISUnequipAction),
                           then put it back on (ISWearClothing), item after item: the server
                           sends SyncClothing (17) and SyncVisuals (18) to the players in range.
                           One action at a time with --equip-item-every-s (default 0: off)
      --queue-done-after-load  send LoginQueueDone (3) when the real client does, at the end of
                           its load (here: the first whole chunk area around the player in the
                           world, or 30 s in the world), not on admission as the game's own load
                           tester does; a server's admission queue then holds the slot for the
                           whole load. A `queue` line at the end (default: on admission)
      --chat-every-s S     every S s each player sends ChatMessageFromPlayer (272), say and
                           general by turns (say first), as the real client: the chat id the
                           server gave in PlayerJoinChat (270), the username as author, the text
                           `<username> <seq>`. A `chat` line a player at the end (default 0: off)
      --rx-log DIR         every player logs each Equip, State, SyncClothing, SyncVisuals and
                           ChatMessageToPlayer (273) it receives, one line each, to
                           DIR/rx-<client>.log: unix ms, ms since start, the type, who= the
                           sender's online id (-1 for Chat), own= 1 if about itself, len=, and
                           status= (Equip), state= stage= (State) or chat= id= author= text=
                           (Chat, the text last); its own sends as tx: lines; an `rx_log` line
                           (and a `chat` line) a player at the end (for floor 2: what crossed
                           the door's line).
                           The player's own Equip, State and NetTimedAction sends are logged
                           there too, as tx:Equip (primary=), tx:State, tx:NetTimedAction
                           (action= id= item=)
      --rx-frames DIR      with --voice on, every player saves the voice it receives: one file
                           a talker heard, DIR/rx-<its online id>-<talker id>.frames, a header
                           line `# listener= talker= first_seq= last_seq= packets= seq_gaps=`
                           and each payload (after 2f, the sequence and the talker id) in hex,
                           in arrival order (the --talk-frames format); about 125 bytes a
                           packet on disk, written as received; a voice_rx_frames line each
      --stop-file PATH     end the run (goodbyes, end lines) as soon as PATH exists, even
                           before --seconds; the file is left as it is
      --crowd X,Y,R        every client walks to its own spot in a disc of radius R round
                           (X,Y), evenly dense; the --talkers spread evenly over it too
                           (D2's town-centre crowd); like --at, at --speed
      --at X,Y[;X,Y...]    client k walks straight to the k-th tile at --speed and stands
                           there (an admin teleports there instead); one tile per client
  knox-loadclient mock-server --listen HOST:PORT [--seconds S] [--chunk-bytes B] [--voice]
                           [--voice-fault forward-all|spoil-talker=ID|no-radio|drop-burst-start=K]
                           [--world-tick-ms T] [--pause-at-s A --pause-s P]
                           [--burst-every-s S [--burst-n N] [--burst-bytes B]]
                           --voice: answers RakVoice and relays SyncRadioData and voice by the
                           stock rule; prints MOCK VOICE lines per player at the end;
                           --voice-fault forward-all (a control): voice to every open channel
                           --voice-fault spoil-talker=ID (a control): talker ID's voice is
                           forwarded with every payload byte after its first replaced by filler
                           --voice-fault drop-burst-start=K (a control): each talker's first K
                           packets after 100 ms or more of none are not forwarded
                           --voice-fault no-radio (a control): the stock rule on each table's
                           own entry only, so voice heard by radio is not forwarded
                           --burst-every-s S: every S s, N ObjectModData (default 414) of B
                           filler bytes (default 1200) to every player in the world at once,
                           ReliableOrdered (a stand-in for the real server's mod-data burst)
                           --world-tick-ms T: one empty zombie sync every T ms to each player
                           in the world (a server's steady tick; default 0, none)
                           --pause-at-s A --pause-s P (a control): from A s, P s of nothing at
                           all (no receive, no send), as a frozen server; once
  knox-loadclient raknet-check --server HOST:PORT
  knox-loadclient raknet-serve --listen HOST:PORT [--seconds S] [--protocol P] [--password X]
                           the production RakNet server side (raknet::server) on a UDP socket:
                           echoes each user packet with its PZ type + 1000, as RefPeer's native
                           server does, for the native-client conformance test
  knox-loadclient replay-check CAPTURE [--client N] [--messages] [--write-fixture OUT]
                           a real-server capture (knox-udp-recorder relay log; --messages for a
                           message log such as tests/fixtures/real-server-login.msgs) through this
                           client's player and the mock's strict parser, offline
  knox-loadclient voice-capture CAPTURE
                           a relay capture's voice, as knox-voip's 8 capture rows: the channel
                           request and reply, the voice header, rate, TOC, sizes, SyncRadioData,
                           and voice forwarded byte for byte to the capture's other clients
  knox-loadclient voice-frames CAPTURE [--talker ID] [--received-by N] [--seqs]
                           the voice frames one client sent in a relay capture (the talker
                           with the most, or ID), one in hex a line, for --talk-frames;
                           --received-by N: those the relay's client N (its `client N =` log
                           line) received instead, in arrival order; --seqs: each message's
                           `<sequence> <capture ms>` a line instead of its frame
  knox-loadclient witness-capture CAPTURE [--client N] [--messages]
                           witness lines for one client of a capture, from its own requests and
                           the server's chunk parts (any client: the game's, the load tester's
                           or this one), on stdout
  knox-loadclient witness-compare FILE... [--expect-same]
                           chunk by chunk: did every sighting hash the same? (--expect-same:
                           exit 1 if any chunk changed)";

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn num<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    match arg(args, name) {
        Some(s) => s.parse().unwrap_or_else(|_| die(&format!("bad value for {name}: {s}"))),
        None => default,
    }
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}\n\n{USAGE}");
    std::process::exit(2)
}

/// The owner's rule (2026-11-28, src/local.rs): every address this tool sends to, forwards to or
/// listens on is on this machine. Every subcommand's address passes through here before any
/// socket opens; anything else exits 2 with the refusal (tests/cli_local.rs).
fn on_this_machine(a: SocketAddrV4) -> SocketAddrV4 {
    if let Err(e) = knox_loadclient::local::check(SocketAddr::V4(a)) {
        die(&e.to_string());
    }
    a
}

fn v4(s: &str) -> SocketAddrV4 {
    match s.parse::<SocketAddr>() {
        Ok(SocketAddr::V4(a)) => a,
        _ => die(&format!("not an IPv4 HOST:PORT: {s}")),
    }
}

/// xorshift64*, for reproducible layouts and phases.
/// A per-process salt for the RakNet guids: this process's id and the wall clock in
/// nanoseconds, through splitmix64's finaliser.
fn guid_salt() -> u64 {
    let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut z = ns ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn range(&mut self, lo: i32, hi: i32) -> i32 {
        lo + (self.next() % ((hi - lo + 1) as u64)) as i32
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

fn mem_line() -> String {
    let m = sys::memory();
    format!(
        "rss_kb={} footprint_kb={} heap_live_kb={} heap_peak_kb={} allocs={} cpu_user_s={:.2} cpu_sys_s={:.2}",
        m.resident / 1024,
        m.footprint / 1024,
        alloc::live_bytes() / 1024,
        alloc::peak_bytes() / 1024,
        alloc::allocations(),
        m.user_ns as f64 / 1e9,
        m.system_ns as f64 / 1e9
    )
}

fn phases_line() -> String {
    PHASE_NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n}={}", PHASES[i].load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(args: &[String]) -> i32 {
    let servers: Vec<SocketAddrV4> = arg(args, "--server")
        .unwrap_or_else(|| die("--server is required"))
        .split(',')
        .map(|a| on_this_machine(v4(a.trim())))
        .collect();
    let server = servers[0];
    let server_list = servers.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",");
    let clients: u32 = num(args, "--clients", 0);
    if clients == 0 {
        die("--clients must be at least 1");
    }
    let seconds: u64 = num(args, "--seconds", 120);
    let layout = arg(args, "--layout").unwrap_or_else(|| "server".into());
    let join_ms: u64 = num(args, "--join-ms", 150);
    let radio_log: u32 = num(args, "--radio-log", 16u32);
    let threads: usize = num(args, "--threads", 4usize).clamp(1, 64);
    let radius: f32 = num(args, "--radius", 12.0);
    let path = match arg(args, "--path").as_deref().unwrap_or("circle") {
        "circle" => Path::Circle { radius },
        "line" => Path::Line { length: radius },
        "still" => Path::Still,
        p => die(&format!("unknown --path {p}")),
    };
    let speed: f32 = num(args, "--speed", 7.0 / 3.6);
    if !(0.0..=20.0).contains(&speed) {
        die("--speed must be 0..20 tiles/s (the server's Speed anticheat kicks above 20)");
    }
    let update_ms: u64 = num(args, "--update-ms", 600);
    if update_ms == 0 || update_ms > 25_000 {
        die("--update-ms must be 1..25000 (the server strikes a player silent for 30 s)");
    }
    let zombies = match arg(args, "--zombies").as_deref().unwrap_or("echo") {
        "echo" => ZombieMode::Echo,
        "off" => ZombieMode::Off,
        z => die(&format!("unknown --zombies {z}")),
    };
    let log_dir = arg(args, "--log-dir");
    let prefix = arg(args, "--name-prefix").unwrap_or_else(|| "Knox".into());
    let first_id: u32 = num(args, "--first-id", 1);
    let version = arg(args, "--version").unwrap_or_else(|| "42.22.2".into());
    let report_s: u64 = num(args, "--report-s", 10);
    let witnesses: u32 = num(args, "--witness", 0);
    let witness_every_s: u64 = num(args, "--witness-every-s", 0);
    let voice_on = match arg(args, "--voice").as_deref().unwrap_or("off") {
        "on" => true,
        "off" => false,
        v => die(&format!("unknown --voice {v}")),
    };
    let talkers: u32 = num(args, "--talkers", 0);
    let rx_frames = arg(args, "--rx-frames").map(std::path::PathBuf::from);
    let rx_log = arg(args, "--rx-log").map(std::path::PathBuf::from);
    let talk_bursts: Option<(u64, u64, u64)> = arg(args, "--talk-bursts").map(|s| {
        let v: Vec<u64> = s.split(':').map(|x| x.parse().unwrap_or_else(|_| die("--talk-bursts takes ON:OFF[:JITTER] in ms"))).collect();
        match v[..] {
            [on, off] => (on, off, 0),
            [on, off, j] => (on, off, j),
            _ => die("--talk-bursts takes ON:OFF[:JITTER] in ms"),
        }
    });
    if let Some((on, off, j)) = talk_bursts {
        if talkers == 0 {
            die("--talk-bursts needs --talkers");
        }
        if on < 20 || off < 20 || j >= on.min(off) {
            die("--talk-bursts: ON and OFF at least 20 ms, JITTER less than both");
        }
    }
    let burst_seed: u64 = num(args, "--burst-seed", 1);
    let equip_every_s: u64 = num(args, "--equip-every-s", 0);
    let equip_item_every_s: u64 = num(args, "--equip-item-every-s", 0);
    let dressed = args.iter().any(|a| a == "--dressed");
    let clothes_every_s: u64 = num(args, "--clothes-every-s", 0);
    if equip_every_s > 0 && (equip_item_every_s > 0 || clothes_every_s > 0) {
        die("--equip-every-s goes with neither --equip-item-every-s nor --clothes-every-s");
    }
    if clothes_every_s > 0 && !dressed {
        die("--clothes-every-s needs --dressed (clothes to take off)");
    }
    let chat_every_s: u64 = num(args, "--chat-every-s", 0);
    let walk_states = args.iter().any(|a| a == "--walk-states");
    let queue_done_after_load = args.iter().any(|a| a == "--queue-done-after-load");
    let stop_go: Option<(u64, u64)> = arg(args, "--stop-go").map(|v| {
        let bad = || -> ! { die(&format!("--stop-go wants WALK_S:STAND_S (seconds, both above 0), not {v}")) };
        let (w, st) = v.split_once(':').unwrap_or_else(|| bad());
        let (w, st): (f64, f64) = (w.parse().unwrap_or_else(|_| bad()), st.parse().unwrap_or_else(|_| bad()));
        if !(w > 0.0 && st > 0.0) {
            bad();
        }
        ((w * 1000.0) as u64, (st * 1000.0) as u64)
    });
    // --acks held (the default: as the game's client), per-datagram (r11's; also
    // --ack-per-datagram), world (at once until in the world, then held).
    let acks_mode = if args.iter().any(|a| a == "--ack-per-datagram") {
        "per-datagram".to_string()
    } else {
        arg(args, "--acks").unwrap_or_else(|| "held".into())
    };
    if !matches!(acks_mode.as_str(), "held" | "per-datagram" | "world") {
        die(&format!("--acks wants held, per-datagram or world, not {acks_mode}"));
    }
    let mut radios: std::collections::BTreeMap<u32, Vec<(i32, i32)>> = std::collections::BTreeMap::new();
    if let Some(spec) = arg(args, "--radio") {
        if !voice_on {
            die("--radio needs --voice on");
        }
        for item in spec.split(';').filter(|s| !s.trim().is_empty()) {
            let bad = |_: ()| -> ! { die(&format!("--radio: {item:?} is not N=FREQ:RANGE")) };
            let (n, fr) = item.trim().split_once('=').unwrap_or_else(|| bad(()));
            let (f, r) = fr.split_once(':').unwrap_or_else(|| bad(()));
            let n: u32 = n.parse().unwrap_or_else(|_| bad(()));
            let f: i32 = f.parse().unwrap_or_else(|_| bad(()));
            let r: i32 = r.parse().unwrap_or_else(|_| bad(()));
            if f == 0 {
                die("--radio: frequency 0 is every player's own entry; use another");
            }
            if r <= 0 {
                die("--radio: a range of 0 or less matches nothing");
            }
            if n == 0 || n > clients {
                die(&format!("--radio: client {n} is not one of this run's 1..{clients}"));
            }
            radios.entry(n).or_default().push((f, r));
        }
    }
    if let Some(d) = rx_frames.as_ref() {
        if !voice_on {
            die("--rx-frames needs --voice on");
        }
        std::fs::create_dir_all(d).unwrap_or_else(|e| die(&format!("--rx-frames {}: {e}", d.display())));
    }
    let stop_file = arg(args, "--stop-file").map(std::path::PathBuf::from);
    if stop_file.as_ref().is_some_and(|f| f.exists()) {
        die("--stop-file exists already: remove it first");
    }
    let talk_from_s: u64 = num(args, "--talk-from-s", 0);
    let talk_to_s: u64 = num(args, "--talk-to-s", u64::MAX / 1000);
    if talk_to_s <= talk_from_s {
        die("--talk-to-s must be after --talk-from-s");
    }
    if talkers > 0 && !voice_on {
        die("--talkers needs --voice on");
    }
    let at: Option<Vec<(f32, f32)>> = arg(args, "--at").map(|s| {
        s.split(';')
            .map(|t| {
                let v: Vec<f32> = t.split(',').map(|n| n.trim().parse().unwrap_or_else(|_| die(&format!("bad --at tile: {t}")))).collect();
                if v.len() != 2 {
                    die(&format!("bad --at tile (X,Y): {t}"));
                }
                (v[0], v[1])
            })
            .collect()
    });
    let crowd_arg = arg(args, "--crowd");
    let at = match arg(args, "--crowd") {
        None => at,
        Some(_) if at.is_some() => die("--crowd and --at exclude each other"),
        Some(c) => {
            let v: Vec<f32> = c.split(',').map(|n| n.trim().parse().unwrap_or_else(|_| die(&format!("bad --crowd: {c}")))).collect();
            if v.len() != 3 || v[2] <= 0.0 {
                die("--crowd takes X,Y,R with R above 0");
            }
            Some(knox_loadclient::layout::crowd(clients as usize, talkers as usize, v[0], v[1], v[2]))
        }
    };
    let talk_frames: Option<std::sync::Arc<Vec<Vec<u8>>>> = arg(args, "--talk-frames").map(|p| {
        let text = std::fs::read_to_string(&p).unwrap_or_else(|e| die(&format!("cannot read {p}: {e}")));
        let f = knox_loadclient::voice_capture::parse_frames(&text).unwrap_or_else(|e| die(&format!("--talk-frames {p}: {e}")));
        std::sync::Arc::new(f)
    });
    let talk_on_arrival = args.iter().any(|a| a == "--talk-on-arrival");
    if talk_on_arrival && at.is_none() {
        die("--talk-on-arrival needs --at or --crowd (a tile to arrive at)");
    }
    if at.as_ref().is_some_and(|a| a.len() != clients as usize) {
        die("--at needs exactly one X,Y per client");
    }
    if at.is_some() && speed <= 0.0 {
        die("--at needs --speed above 0");
    }
    if witnesses > 0 && log_dir.is_none() {
        die("--witness needs --log-dir (the witness files go there)");
    }

    let fd_limit = sys::raise_fd_limit((clients as u64) * 2 + 256);
    if fd_limit < clients as u64 + 64 {
        eprintln!("open-file limit {fd_limit} is too low for {clients} clients");
        return 2;
    }
    if let Some(d) = &log_dir {
        std::fs::create_dir_all(d).expect("create --log-dir");
    }
    let base_mem = sys::memory();
    let base_heap = alloc::live_bytes();
    println!(
        "KNOX LOADCLIENT | start | server={server_list} clients={clients} layout={layout} seconds={seconds} join_ms={join_ms} threads={threads} path={path:?} at={} voice={voice_on} talkers={talkers} talk_s={talk_from_s}..{} talk_on_arrival={talk_on_arrival} talk_frames={} radio_log={radio_log} radios={} talk_bursts={} equip_every_s={equip_every_s} equip_item_every_s={equip_item_every_s} dressed={dressed} clothes_every_s={clothes_every_s} chat_every_s={chat_every_s} queue_done_after_load={queue_done_after_load} rx_log={} walk_states={walk_states} stop_go={} acks={} speed={speed:.3} update_ms={update_ms} zombies={zombies:?} fd_limit={fd_limit} witnesses={witnesses} witness_every_s={witness_every_s} | {}",
        match (&crowd_arg, &at) {
            (Some(c), _) => format!("crowd({c})"),
            (None, Some(a)) => a.iter().map(|(x, y)| format!("{x},{y}")).collect::<Vec<_>>().join(";"),
            (None, None) => "-".into(),
        },
        if talk_to_s == u64::MAX / 1000 { "end".to_string() } else { talk_to_s.to_string() },
        talk_frames.as_ref().map(|f| format!("{}x{}..{}B", f.len(), f.iter().map(Vec::len).min().unwrap_or(0), f.iter().map(Vec::len).max().unwrap_or(0))).unwrap_or_else(|| "placeholder".into()),
        if radios.is_empty() {
            "-".to_string()
        } else {
            radios.iter().flat_map(|(n, v)| v.iter().map(move |(f, r)| format!("{n}={f}:{r}"))).collect::<Vec<_>>().join(";")
        },
        talk_bursts.map(|(a, b, c)| format!("{a}:{b}:{c}/seed{burst_seed}")).unwrap_or_else(|| "-".into()),
        rx_log.as_ref().map(|d| d.display().to_string()).unwrap_or_else(|| "-".into()),
        stop_go.map(|(w, st)| format!("{w}:{st}ms")).unwrap_or_else(|| "-".into()),
        acks_mode,
        mem_line()
    );

    let mut rng = Rng(0x6b6e_6f78_1234_5678);
    // The RakNet guids differ from run to run and process to process: a server takes a second
    // connection with a guid it already has for the same machine reconnecting ("already
    // connected", found by knox-frontdoor with two load-client processes, 2026-11-30). Only the
    // guid takes the salt; the layout's draws stay the fixed sequence they were.
    let guid_salt = guid_salt();
    println!("KNOX LOADCLIENT | guid_salt={guid_salt:016x}");
    let mut shards: Vec<Vec<Slot<Player>>> = (0..threads).map(|_| Vec::new()).collect();
    for k in 0..clients {
        let index = first_id + k;
        let goto = at.as_ref().map(|a| a[k as usize]);
        let requested = match layout.as_str() {
            _ if goto.is_some() => goto,
            "town" => Some(((10630 + rng.range(-40, 40)) as f32, (9790 + rng.range(-40, 40)) as f32)),
            "spread" => Some((rng.range(6200, 11800) as f32, rng.range(6200, 11800) as f32)),
            "server" => None,
            l => die(&format!("unknown --layout {l}")),
        };
        let username = format!("{prefix}{index}");
        let witness = (k < witnesses).then_some(knox_loadclient::witness::Schedule { every_ms: witness_every_s * 1000 });
        let cfg = PlayerConfig {
            index,
            password: username.clone(),
            username,
            version: version.clone(),
            requested_spawn: requested,
            // A witness stands still, so its area stays the same between downloads.
            path: match goto {
                Some((x, y)) => Path::Goto { x, y },
                None if witness.is_some() => Path::Still,
                None => path,
            },
            speed,
            update_ms,
            zombies,
            chunk_grid: 13,
            phase: rng.unit() * std::f32::consts::TAU,
            witness,
            voice: match (voice_on, k < talkers) {
                (false, _) => player::Voice::Off,
                (true, false) => player::Voice::Listen,
                (true, true) => player::Voice::Talk,
            },
        };
        let log = log_dir.as_ref().map(|d| {
            std::fs::File::create(format!("{d}/fake-{index}.log")).expect("create client log")
        });
        let guid = (rng.next() ^ guid_salt) | 1;
        let to = servers[k as usize % servers.len()];
        let mut p = Player::new(cfg, to, guid, log);
        p.rak.set_coalesce_acks(acks_mode == "held");
        p.hold_acks_in_world = acks_mode == "world";
        if witness.is_some() {
            let d = log_dir.as_ref().unwrap();
            let mut f = std::fs::File::create(format!("{d}/witness-{index}.txt")).expect("create witness file");
            use std::io::Write as _;
            let _ = writeln!(
                f,
                "# witness {index} (\"{prefix}{index}\"), server {to}, every {witness_every_s} s. Format:\n\
                 # WITNESS <clock UTC> <ms since start> <client> <round> <wx> <wy> <request> <compressed size> <parts> <sha256 of the compressed bytes>"
            );
            p.b.set_witness_out(Box::new(f));
        }
        p.b.set_talk_window(talk_from_s * 1000, talk_to_s * 1000);
        p.b.set_talk_on_arrival(talk_on_arrival);
        if let Some(f) = talk_frames.as_ref() {
            p.b.set_talk_frames(f.clone(), k as usize * f.len() / talkers.max(1) as usize);
        }
        if let Some(d) = rx_frames.as_ref() {
            p.b.set_rx_frames_dir(d.clone());
        }
        p.b.set_equip_every_ms(equip_every_s * 1000);
        p.b.set_equip_item_every_ms(equip_item_every_s * 1000);
        p.b.set_dressed(dressed);
        p.b.set_clothes_every_ms(clothes_every_s * 1000);
        p.b.set_chat_every_ms(chat_every_s * 1000);
        p.b.set_queue_done_after_load(queue_done_after_load);
        if let Some(d) = rx_log.as_ref() {
            p.b.set_rx_log_dir(d).unwrap_or_else(|e| die(&format!("--rx-log {}: {e}", d.display())));
        }
        p.b.set_walk_states(walk_states);
        if let Some((w, st)) = stop_go {
            p.b.set_stop_go(w, st);
        }
        if let Some((on, off, j)) = talk_bursts {
            p.b.set_talk_bursts(on, off, j, burst_seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        if let Some(r) = radios.get(&(k + 1)) {
            p.b.set_radios(r.clone());
        }
        if let (true, Some(d)) = (voice_on, log_dir.as_ref()) {
            if k < radio_log {
                let f = std::fs::File::create(format!("{d}/radio-{index}.txt")).expect("create radio log");
                p.b.set_radio_out(Box::new(std::io::BufWriter::new(f)));
            }
            let f = std::fs::File::create(format!("{d}/voice-{index}.txt")).expect("create voice log");
            p.b.set_voice_seconds_out(Box::new(std::io::BufWriter::new(f)));
        }
        shards[k as usize % threads].push(Slot::to(p, k as u64 * join_ms, SocketAddr::V4(to)));
    }
    let after_build = sys::memory();
    let clock = Clock::new();
    let shared = Shared::new();
    let stop_ms = (clients as u64 - 1) * join_ms + seconds * 1000;
    let mut handles = Vec::new();
    for shard in shards {
        let (c, sh) = (clock.clone(), shared.clone());
        let cfg = WorkerConfig { server: SocketAddr::V4(server), tick_ms: 5, stop_ms, linger_ms: 1500 };
        handles.push(std::thread::spawn(move || run_worker(shard, cfg, c, sh)));
    }
    // SIGTERM (what a harness sends to end a run) and SIGINT stop the run as the stop file does,
    // so the end lines (gaps, link, voice) are printed either way.
    sys::catch_term();
    let t0 = Instant::now();
    let mut peak_rss = 0u64;
    let mut peak_in_world = 0i64;
    let mut rss_at_peak_world = 0u64;
    let mut heap_at_peak_world = 0i64;
    let mut next_report = report_s;
    let (mut link_prev, mut dg_prev, mut t_prev) = (knox_loadclient::link::Link::default(), (0u64, 0u64), 0.0f64);
    let mut stop_logged = false;
    while !handles.iter().all(|h| h.is_finished()) {
        std::thread::sleep(Duration::from_millis(200));
        if !stop_logged {
            let why = if stop_file.as_ref().is_some_and(|f| f.exists()) { Some("stop file found") } else { sys::term_signal() };
            if let Some(why) = why {
                stop_logged = true;
                shared.stop.store(true, Ordering::Relaxed);
                println!("KNOX LOADCLIENT | t={}s | {why}: stopping", t0.elapsed().as_secs());
            }
        }
        let m = sys::memory();
        peak_rss = peak_rss.max(m.resident);
        let iw = PHASES[player::Phase::InWorld as usize].load(Ordering::Relaxed);
        if iw > peak_in_world {
            peak_in_world = iw;
            rss_at_peak_world = m.resident;
            heap_at_peak_world = alloc::live_bytes();
        } else if iw == peak_in_world && iw > 0 {
            rss_at_peak_world = rss_at_peak_world.max(m.resident);
            heap_at_peak_world = heap_at_peak_world.max(alloc::live_bytes());
        }
        let el = t0.elapsed().as_secs();
        if report_s > 0 && el >= next_report {
            next_report += report_s;
            let (din, dout) = (shared.datagrams_in.load(Ordering::Relaxed), shared.datagrams_out.load(Ordering::Relaxed));
            // Since the last report: the link (`link`) and the datagram rate per player in the
            // world (each way, all datagrams, ACKs included).
            let t = t0.elapsed().as_secs_f64();
            let link = shared.link.load();
            let per = (t - t_prev).max(1e-3) * iw.max(1) as f64;
            println!(
                "KNOX LOADCLIENT | t={el}s | {} | dgrams in={din} out={dout} send_errors={} max_loop_ms={} | {} | period: {} | per player in world: dgrams_in_per_s={:.1} dgrams_out_per_s={:.1}",
                phases_line(),
                shared.send_errors.load(Ordering::Relaxed),
                shared.max_loop_us.swap(0, Ordering::Relaxed) / 1000,
                mem_line(),
                link.since(&link_prev).line(),
                (din - dg_prev.0) as f64 / per,
                (dout - dg_prev.1) as f64 / per
            );
            (link_prev, dg_prev, t_prev) = (link, (din, dout), t);
        }
    }
    let mut players: Vec<Player> = Vec::new();
    for h in handles {
        match h.join() {
            Ok(Ok(slots)) => players.extend(slots.into_iter().map(|s| s.agent)),
            Ok(Err(e)) => eprintln!("worker failed: {e}"),
            Err(_) => eprintln!("worker panicked"),
        }
    }
    players.sort_by_key(|p| p.b.cfg.index);
    let ever = player::EVER_IN_WORLD.load(Ordering::Relaxed);
    let mut outcomes: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let (mut chunks, mut owned, mut updates, mut resends) = (0u64, 0u64, 0u64, 0u64);
    let mut connect_ms: Vec<u64> = Vec::new();
    for p in &players {
        let o = p.b.outcome.clone().unwrap_or_else(|| "running".into());
        let key = if o.starts_with("kicked") || o.starts_with("access denied") { o.clone() } else { o.split(':').next().unwrap().to_string() };
        *outcomes.entry(key).or_default() += 1;
        chunks += p.b.stats.chunks_received;
        owned += p.b.zombies.owned() as u64;
        updates += p.b.stats.updates_sent;
        resends += p.rak.session.as_ref().map(|s| s.stats.resends).unwrap_or(0);
        if let Some(ms) = p.b.stats.in_world_ms {
            connect_ms.push(ms);
        }
    }
    connect_ms.sort_unstable();
    let pct = |q: f64| connect_ms.get(((connect_ms.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0);
    let heap_per = if peak_in_world > 0 { (heap_at_peak_world - base_heap) as f64 / peak_in_world as f64 / 1024.0 } else { 0.0 };
    let rss_per = if peak_in_world > 0 {
        (rss_at_peak_world.saturating_sub(base_mem.resident)) as f64 / peak_in_world as f64 / 1024.0
    } else {
        0.0
    };
    println!(
        "KNOX LOADCLIENT | done | clients={clients} reached_world={ever} in_world_peak={peak_in_world} | connect_ms p50={} p90={} max={} | updates_sent={updates} chunks_received={chunks} zombies_owned_at_end={owned} raknet_resends={resends} | outcomes={outcomes:?}",
        pct(0.5), pct(0.9), pct(1.0)
    );
    {
        // The login queue: who waited, the longest wait and line, and when LoginQueueDone went.
        let mut waits: Vec<u64> = players.iter().map(|p| p.b.queued_ms_total).filter(|&w| w > 0).collect();
        waits.sort_unstable();
        let q = |v: &[u64], f: f64| v.get(((v.len() as f64 - 1.0) * f).round() as usize).copied().unwrap_or(0);
        let mut done: Vec<u64> = players.iter().filter_map(|p| p.b.queue_done_after_ms).collect();
        done.sort_unstable();
        println!(
            "KNOX LOADCLIENT | queue | waited={} wait_s p50={:.1} p90={:.1} max={:.1} | most_place={} | queue_done_sent={} after_ms p50={} p90={} max={} | done_after_load={queue_done_after_load}",
            waits.len(),
            q(&waits, 0.5) as f64 / 1000.0,
            q(&waits, 0.9) as f64 / 1000.0,
            q(&waits, 1.0) as f64 / 1000.0,
            players.iter().map(|p| p.b.queue_place_max).max().unwrap_or(0),
            done.len(),
            q(&done, 0.5),
            q(&done, 0.9),
            q(&done, 1.0)
        );
    }
    let mut link = knox_loadclient::link::Link::default();
    for p in &players {
        link.add(&p.link());
    }
    println!("KNOX LOADCLIENT | link | whole run, every player: {}", link.line());
    // How the players answered the server's datagrams (request 11): ACK datagrams sent against
    // numbered datagrams received, and the server's reliable messages that came twice (on a
    // lossless link, a resend the server made because an ACK came late or not at all).
    let (mut num_in, mut acks_out, mut naks_out, mut dups) = (0u64, 0u64, 0u64, 0u64);
    for p in &players {
        if let Some(st) = p.rak.session.as_ref().map(|s| s.stats) {
            num_in += st.numbered_in;
            acks_out += st.datagrams_out.saturating_sub(st.numbered_out + st.naks_out);
            naks_out += st.naks_out;
            dups += st.duplicates;
        }
    }
    println!(
        "KNOX LOADCLIENT | acks | mode={} numbered_in={num_in} acks_out={acks_out} ({:.3} a numbered datagram) naks_out={naks_out} duplicates_in={dups}",
        acks_mode,
        if num_in > 0 { acks_out as f64 / num_in as f64 } else { 0.0 }
    );
    // The longest server-to-client silence of each player in the world (for the front door's
    // server switches), the worst first.
    let mut gaps: Vec<(u64, String)> = players.iter().filter_map(|p| p.b.gap_line().map(|l| (p.b.stats.longest_gap_ms, l))).collect();
    gaps.sort_by_key(|g| std::cmp::Reverse(g.0));
    if !gaps.is_empty() {
        let v: Vec<u64> = gaps.iter().rev().map(|g| g.0).collect();
        let q = |f: f64| v[((v.len() - 1) as f64 * f).round() as usize];
        println!(
            "KNOX LOADCLIENT | gaps | longest server-to-client PZ silence per player in the world: n={} p50={} p99={} max={} ms",
            v.len(),
            q(0.5),
            q(0.99),
            q(1.0)
        );
    }
    for (_, l) in &gaps {
        println!("{l}");
    }
    // knox-server's form: a line for every player (never-heard included), then the summary over
    // the players that heard the server in the world.
    for p in &players {
        println!("{}", p.b.silence_line());
    }
    let mut heard: Vec<u64> = players.iter().filter(|p| p.b.stats.pz_in_world > 0).map(|p| p.b.stats.longest_gap_ms).collect();
    heard.sort_unstable();
    let sq = |f: f64| heard.get(((heard.len().max(1) - 1) as f64 * f).round() as usize).copied().unwrap_or(0);
    println!(
        "silence-summary players {} p50 {} p99 {} max {} never-heard {}",
        heard.len(),
        sq(0.5),
        sq(0.99),
        sq(1.0),
        players.len() - heard.len()
    );
    for p in &players {
        for l in p.b.voice_lines() {
            println!("{l}");
        }
    }
    if walk_states {
        for p in &players {
            println!("{}", p.b.states_line());
        }
    }
    if equip_item_every_s > 0 || clothes_every_s > 0 {
        for p in &players {
            println!("{}", p.b.items_line());
        }
    }
    if equip_every_s > 0 || equip_item_every_s > 0 || clothes_every_s > 0 {
        for p in &players {
            println!("{}", p.b.equip_line());
        }
    }
    if chat_every_s > 0 || rx_log.is_some() {
        for p in &players {
            println!("{}", p.b.chat_line());
        }
    }
    for p in players.iter_mut() {
        for l in p.b.finish_rx_frames() {
            println!("{l}");
        }
        if let Some(l) = p.b.finish_rx_log() {
            println!("{l}");
        }
    }
    println!(
        "KNOX LOADCLIENT | memory | baseline_rss_kb={} after_build_rss_kb={} peak_rss_kb={} rss_at_world_peak_kb={} | per client in world: rss_kb={rss_per:.1} heap_kb={heap_per:.1}",
        base_mem.resident / 1024,
        after_build.resident / 1024,
        peak_rss / 1024,
        rss_at_peak_world / 1024
    );
    let summed: usize = players.iter().map(|p| p.heap_bytes()).sum();
    drop(players);
    drop(connect_ms);
    drop(outcomes);
    // The end lines' own collections (the `gap` lines and the heard list, r7 on) are output, not
    // the players' state: alive here they read as about 0.2 KB a player "after dropping them".
    drop(gaps);
    drop(heard);
    println!(
        "KNOX LOADCLIENT | leak check | heap accounted by players at end={} KB | live heap before players={} KB, after dropping them={} KB",
        summed / 1024,
        base_heap / 1024,
        alloc::live_bytes() / 1024
    );
    if ever == 0 { 1 } else { 0 }
}

fn mock_server(args: &[String]) -> i32 {
    let listen = on_this_machine(v4(&arg(args, "--listen").unwrap_or_else(|| "127.0.0.1:37421".into())));
    let seconds: u64 = num(args, "--seconds", 0);
    let sock = UdpSocket::bind(listen).expect("bind --listen");
    sock.set_nonblocking(true).unwrap();
    let mut srv = MockPzServer::new(listen);
    srv.chunk_bytes = num(args, "--chunk-bytes", 1200usize);
    srv.voice = args.iter().any(|a| a == "--voice");
    let fault = arg(args, "--voice-fault");
    match fault.as_deref() {
        None => {}
        Some("forward-all") => srv.voice_forward_all = true,
        Some("no-radio") => srv.voice_no_radio = true,
        Some(f) if f.starts_with("drop-burst-start=") => {
            srv.voice_drop_burst_start = f["drop-burst-start=".len()..].parse().unwrap_or_else(|_| die("--voice-fault drop-burst-start=K needs a count"))
        }
        Some(f) if f.starts_with("spoil-talker=") => {
            srv.voice_spoil = Some(f["spoil-talker=".len()..].parse().unwrap_or_else(|_| die("--voice-fault spoil-talker=ID needs a talker online id")))
        }
        Some(f) => die(&format!("unknown --voice-fault {f}")),
    }
    if fault.is_some() && !srv.voice {
        die("--voice-fault needs --voice");
    }
    srv.world_tick_ms = num(args, "--world-tick-ms", 0u64);
    srv.burst_every_ms = num(args, "--burst-every-s", 0u64) * 1000;
    srv.burst_n = num(args, "--burst-n", 414usize);
    srv.burst_bytes = num(args, "--burst-bytes", 1200usize);
    // A stall for controls: from --pause-at-s for --pause-s the mock does nothing at all (no
    // receive, no send, no timers), as a server frozen by a long pause would; once.
    let pause_at_ms = num(args, "--pause-at-s", 0u64) * 1000;
    let pause_ms = num(args, "--pause-s", 0u64) * 1000;
    if pause_ms > 0 && pause_at_ms == 0 {
        die("--pause-s needs --pause-at-s");
    }
    let mut paused_logged = false;
    let t0 = Instant::now();
    let mut buf = vec![0u8; 65536];
    let mut next_report = Instant::now() + Duration::from_secs(10);
    println!("MOCK SERVER | listening on {listen}");
    loop {
        let now = t0.elapsed().as_millis() as u64;
        if pause_ms > 0 && now >= pause_at_ms && now < pause_at_ms + pause_ms {
            if !paused_logged {
                paused_logged = true;
                println!("MOCK SERVER | t={now}ms | paused for {pause_ms} ms: no receive, no send");
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let mut busy = false;
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, SocketAddr::V4(from))) => {
                    busy = true;
                    srv.on_udp(now, from, &buf[..n], &mut |to, d| {
                        let _ = sock.send_to(d, to);
                    });
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        srv.rak.poll(now, &mut |to, d| {
            let _ = sock.send_to(d, to);
        });
        srv.world_tick(now, &mut |to, d| {
            let _ = sock.send_to(d, to);
        });
        srv.burst_tick(now, &mut |to, d| {
            let _ = sock.send_to(d, to);
        });
        srv.action_tick(now, &mut |to, d| {
            let _ = sock.send_to(d, to);
        });
        if Instant::now() >= next_report || (seconds > 0 && t0.elapsed().as_secs() >= seconds) {
            next_report += Duration::from_secs(10);
            let errs: Vec<String> = srv.peers.values().flat_map(|p| p.errors.iter().cloned()).take(5).collect();
            let max_speed = srv.peers.values().map(|p| p.max_speed).fold(0.0f32, f32::max);
            println!(
                "MOCK SERVER | t={}s peers={} {:?} max_speed={max_speed:.2} first_errors={errs:?}",
                t0.elapsed().as_secs(),
                srv.peers.len(),
                srv.totals
            );
            if seconds > 0 && t0.elapsed().as_secs() >= seconds {
                for (id, v) in &srv.voice_by_id {
                    println!("MOCK VOICE | player={id} in_packets={} in_bytes={} out_packets={} out_bytes={}", v[0], v[1], v[2], v[3]);
                }
                return if srv.totals.errors == 0 { 0 } else { 1 };
            }
        }
        if !busy {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

/// `raknet-serve`: `raknet::server` on a real socket (this machine only). Every user packet
/// comes back with its PZ type + 1000, in the class it came in; events and stats are printed.
fn raknet_serve(args: &[String]) -> i32 {
    use knox_loadclient::raknet::server::{Event as SEvent, RakServer, ServerConfig};
    let listen = on_this_machine(v4(&arg(args, "--listen").unwrap_or_else(|| "127.0.0.1:37471".into())));
    let seconds: u64 = num(args, "--seconds", 10);
    let mut cfg = ServerConfig::new(listen, 0x6b6e_6f78_5345_5256);
    cfg.protocol = num(args, "--protocol", cfg.protocol);
    cfg.password = arg(args, "--password").unwrap_or_default().into_bytes();
    let sock = UdpSocket::bind(listen).expect("bind --listen");
    sock.set_nonblocking(true).unwrap();
    let mut srv = RakServer::new(cfg);
    // --burst N [--burst-gap-ms G] (request 11): 1 s after a peer connects, N ReliableOrdered
    // user packets of 1,200 bytes, each filling a datagram, all in one transmit (G = 0) or one
    // every G ms; 1.5 s after the last, the ACK datagrams and NAKs the peer sent meanwhile.
    let burst_n: usize = num(args, "--burst", 0);
    let burst_gap: u64 = num(args, "--burst-gap-ms", 0);
    // (peer, connected at, packets sent, stats at the start, last send ms, reported)
    let mut bursts: Vec<(SocketAddrV4, u64, usize, Option<knox_loadclient::raknet::reliability::Stats>, u64, bool)> = Vec::new();
    let t0 = Instant::now();
    let mut buf = vec![0u8; 65536];
    let mut echo: Vec<(SocketAddrV4, Reliability, u8, Vec<u8>)> = Vec::new();
    let (mut users, mut echoed) = (0u64, 0u64);
    println!("RAKSERVE | listening on {listen} | protocol {} | password {} bytes", srv.cfg.protocol, srv.cfg.password.len());
    let mut connected: Vec<(SocketAddrV4, u64)> = Vec::new();
    let on_event = |e: SEvent<'_>, echo: &mut Vec<(SocketAddrV4, Reliability, u8, Vec<u8>)>, users: &mut u64, connected: &mut Vec<(SocketAddrV4, u64)>| {
        let t = t0.elapsed().as_millis();
        match e {
            SEvent::Connected { addr, guid, system_index, mtu } => {
                println!("RAKSERVE | {t} ms | connected {addr} guid={guid:016x} index={system_index} mtu={mtu}");
                connected.push((addr, t as u64));
            }
            SEvent::User { addr, reliability, channel, data } => {
                *users += 1;
                println!("RAKSERVE | {t} ms | user {addr} {reliability:?} ch={channel} {}", hex(data));
                if data.len() >= 3 {
                    let ty = u16::from_be_bytes([data[1], data[2]]).wrapping_add(1000);
                    let mut back = data.to_vec();
                    back[1..3].copy_from_slice(&ty.to_be_bytes());
                    echo.push((addr, reliability, channel, back));
                }
            }
            SEvent::Disconnected { addr, reason } => println!("RAKSERVE | {t} ms | disconnected {addr} {reason:?}"),
        }
    };
    while t0.elapsed().as_secs() < seconds {
        let now = t0.elapsed().as_millis() as u64;
        let mut busy = false;
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, SocketAddr::V4(from))) => {
                    busy = true;
                    srv.on_udp(now, from, &buf[..n], &mut |to, d| {
                        let _ = sock.send_to(d, to);
                    }, &mut |e| on_event(e, &mut echo, &mut users, &mut connected));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        for (to, rel, ch, m) in echo.drain(..) {
            echoed += srv.send(to, rel, ch, &m) as u64;
        }
        if burst_n > 0 {
            for (a, at) in connected.drain(..) {
                bursts.push((a, at, 0, None, 0, false));
            }
            for b in bursts.iter_mut().filter(|b| !b.5) {
                let Some(st) = srv.peer(&b.0).map(|p| p.session.stats) else { b.5 = true; continue };
                if now < b.1 + 1000 {
                    continue;
                }
                if b.3.is_none() {
                    b.3 = Some(st);
                }
                let due = (now - b.1 - 1000).checked_div(burst_gap).map_or(burst_n, |k| (k + 1) as usize);
                while b.2 < burst_n.min(due) {
                    let mut m = vec![knox_loadclient::raknet::id::USER_PACKET, 0x03, 0xe7];
                    m.extend_from_slice(&(b.2 as u32).to_be_bytes());
                    m.resize(1200, 0x5a);
                    srv.send(b.0, Reliability::ReliableOrdered, 0, &m);
                    b.2 += 1;
                    b.4 = now;
                }
                if b.2 == burst_n && now >= b.4 + 1500 {
                    let (s0, s1) = (b.3.unwrap(), st);
                    let acks = s1.acks_in - s0.acks_in;
                    let num = s1.numbered_out - s0.numbered_out;
                    println!(
                        "RAKSERVE | burst | peer={} packets={burst_n} gap_ms={burst_gap} numbered_out={num} acks_in={acks} ({:.3} an ACK datagram a numbered datagram) naks_in={} resends={}",
                        b.0, if num > 0 { acks as f64 / num as f64 } else { 0.0 }, s1.naks_in - s0.naks_in, s1.resends - s0.resends
                    );
                    b.5 = true;
                }
            }
        }
        srv.poll(now, &mut |to, d| {
            let _ = sock.send_to(d, to);
        }, &mut |e| on_event(e, &mut echo, &mut users, &mut connected));
        if !busy {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
    println!(
        "RAKSERVE | done | peers at the end={} connected={} | users={users} echoed={echoed} | {:?}",
        srv.peer_count(),
        srv.connected_count(),
        srv.stats
    );
    0
}

/// `raknet-check`: one RakNet client, three user packets, expects each echoed back by
/// harness/RefPeer.java (type + 1000). Exit 0 only if all three come back.
fn raknet_check(args: &[String]) -> i32 {
    let server = on_this_machine(v4(&arg(args, "--server").unwrap_or_else(|| "127.0.0.1:37421".into())));
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(server).unwrap();
    sock.set_nonblocking(true).unwrap();
    let SocketAddr::V4(local) = sock.local_addr().unwrap() else { unreachable!() };
    let t0 = Instant::now();
    let now = || t0.elapsed().as_millis() as u64;
    let mut c = RakClient::new(0x6b6e6f78_00000001 ^ (local.port() as u64), server, local, b"");
    if let Some(p) = arg(args, "--protocol") {
        c.protocol = p.parse().unwrap();
    }
    c.start(now(), &mut |d| {
        let _ = sock.send(d);
    });
    let mut buf = vec![0u8; 2048];
    let (mut echoes, mut sent) = (0, false);
    let mut result: Option<String> = None;
    while t0.elapsed() < Duration::from_secs(8) && result.is_none() {
        let mut events: Vec<String> = Vec::new();
        while let Ok(n) = sock.recv(&mut buf) {
            let data = buf[..n].to_vec();
            c.on_udp(now(), &data, &mut |d| { let _ = sock.send(d); }, &mut |e| match e {
                Event::Connected { system_index, mtu } => events.push(format!("connected index={system_index} mtu={mtu}")),
                Event::User(m) => events.push(format!("user {}", hex(m))),
                Event::Closed(r) => events.push(format!("closed {}", r.describe())),
            });
        }
        c.poll(now(), &mut |d| { let _ = sock.send(d); }, &mut |e| {
            if let Event::Closed(r) = e {
                events.push(format!("closed {}", r.describe()));
            }
        });
        for e in &events {
            println!("[{:>5} ms] {e}", now());
            if let Some(h) = e.strip_prefix("user ")
                && h.len() == 14 && h.starts_with("86") {
                    let t = u16::from_str_radix(&h[2..6], 16).unwrap();
                    let k = u8::from_str_radix(&h[12..14], 16).unwrap() as u16;
                    if t == 1007 + k && &h[6..12] == "010203" {
                        echoes += 1;
                    }
                }
            if e.starts_with("closed") {
                result = Some(e.clone());
            }
        }
        if c.is_connected() && !sent {
            for k in 0..3u8 {
                c.send(Reliability::ReliableOrdered, 0, &[0x86, 0, 7 + k, 1, 2, 3, k]);
            }
            sent = true;
        }
        if echoes == 3 {
            result = Some("ok".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    c.disconnect(now(), &mut |d| {
        let _ = sock.send(d);
    });
    let s = c.session.as_ref().map(|s| s.stats).unwrap_or_default();
    println!(
        "RAKNET CHECK | result={} echoes={echoes}/3 | datagrams in={} out={} resends={} dup={} decode_errors={} | pings in={} pongs in={}",
        result.clone().unwrap_or_else(|| "timeout".into()),
        s.datagrams_in, s.datagrams_out, s.resends, s.duplicates, s.decode_errors, c.stats.pings_in, c.stats.pongs_in
    );
    if result.as_deref() == Some("ok") { 0 } else { 1 }
}

/// `raknet-burst`: one RakNet client against harness/RefPeer.java's server (the game's own
/// libRakNet, which echoes each user packet with its type + 1000), for request 11's connect
/// question. It connects, then sends N ReliableOrdered packets of B bytes at once and times
/// how long until all N echoes are back: the native server sends them under its own congestion
/// control, which grows with the ACKs it gets. `--hold-acks` holds them as r12 does.
fn raknet_burst(args: &[String]) -> i32 {
    let server = on_this_machine(v4(&arg(args, "--server").unwrap_or_else(|| "127.0.0.1:37421".into())));
    let n: usize = num(args, "--packets", 400);
    let size: usize = num(args, "--size", 1200).max(8);
    let hold = args.iter().any(|a| a == "--hold-acks");
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(server).unwrap();
    sock.set_nonblocking(true).unwrap();
    let SocketAddr::V4(local) = sock.local_addr().unwrap() else { unreachable!() };
    let t0 = Instant::now();
    let now = || t0.elapsed().as_micros() as u64 / 1000;
    let mut c = RakClient::new(0x6b6e6f78_00000b00 ^ (local.port() as u64), server, local, b"");
    c.set_coalesce_acks(hold);
    c.start(now(), &mut |d| {
        let _ = sock.send(d);
    });
    let mut buf = vec![0u8; 2048];
    let (mut connected_ms, mut sent_ms, mut last_echo_ms, mut echoes) = (None, None, None, 0usize);
    let mut closed = None;
    while t0.elapsed() < Duration::from_secs(20) && closed.is_none() && echoes < n {
        let mut got: Vec<(bool, Option<u16>)> = Vec::new();
        while let Ok(k) = sock.recv(&mut buf) {
            let data = buf[..k].to_vec();
            c.on_udp(now(), &data, &mut |d| { let _ = sock.send(d); }, &mut |e| match e {
                Event::Connected { .. } => got.push((true, None)),
                Event::User(m) if m.len() >= 3 => got.push((false, Some(u16::from_be_bytes([m[1], m[2]])))),
                Event::User(_) => {}
                Event::Closed(r) => closed = Some(r.describe()),
            });
        }
        c.flush(now(), &mut |d| { let _ = sock.send(d); }, &mut |_| {});
        c.poll(now(), &mut |d| { let _ = sock.send(d); }, &mut |e| {
            if let Event::Closed(r) = e {
                closed = Some(r.describe());
            }
        });
        for (conn, ty) in got {
            if conn {
                connected_ms.get_or_insert(now());
            }
            if ty == Some(0x0200 + 1000) {
                echoes += 1;
                last_echo_ms = Some(now());
            }
        }
        if c.is_connected() && sent_ms.is_none() {
            for k in 0..n {
                let mut m = vec![0x86, 0x02, 0x00];
                m.extend_from_slice(&(k as u32).to_be_bytes());
                m.resize(size, 0x5a);
                c.send(Reliability::ReliableOrdered, 0, &m);
            }
            c.poll(now(), &mut |d| { let _ = sock.send(d); }, &mut |_| {});
            sent_ms = Some(now());
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    c.disconnect(now(), &mut |d| {
        let _ = sock.send(d);
    });
    let s = c.session.as_ref().map(|s| s.stats).unwrap_or_default();
    let acks_out = s.datagrams_out.saturating_sub(s.numbered_out + s.naks_out);
    let dt = match (sent_ms, last_echo_ms) {
        (Some(a), Some(b)) if echoes == n => format!("{}", b - a),
        _ => "-".into(),
    };
    println!(
        "RAKNET BURST | acks={} | connect_ms={} | echoes {echoes}/{n} of {size} bytes, all back after {dt} ms | numbered in={} acks out={acks_out} | our resends={} server dup={} | {}",
        if hold { "held" } else { "per-datagram" },
        connected_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
        s.numbered_in, s.resends, s.duplicates,
        closed.unwrap_or_else(|| "open".into())
    );
    if echoes == n { 0 } else { 1 }
}

/// `voice-capture`: what a relay capture shows about voice, as knox-voip's 8 rows.
fn voice_capture(args: &[String]) -> i32 {
    use knox_loadclient::{replay, voice_capture};
    let path = args.get(2).filter(|a| !a.starts_with("--")).unwrap_or_else(|| die("voice-capture needs a capture file"));
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("cannot read {path}: {e}")));
    let msgs = voice_capture::messages(&replay::parse_log(&text));
    print!("{}", voice_capture::report(&msgs));
    0
}

/// `voice-frames`: one client's voice frames from a relay capture, for `--talk-frames`.
fn voice_frames(args: &[String]) -> i32 {
    use knox_loadclient::{replay, voice_capture, wire};
    let path = args.get(2).filter(|a| !a.starts_with("--")).unwrap_or_else(|| die("voice-frames needs a capture file"));
    let talker = arg(args, "--talker").map(|t| t.parse::<i32>().unwrap_or_else(|_| die("--talker takes an online id")));
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("cannot read {path}: {e}")));
    let msgs = voice_capture::messages(&replay::parse_log(&text));
    let to = arg(args, "--received-by").map(|c| c.parse::<usize>().unwrap_or_else(|_| die("--received-by takes the relay's client number")));
    let want_seqs = args.iter().any(|a| a == "--seqs");
    let mut seqs = Vec::new();
    let (id, frames, first, last, gaps) =
        voice_capture::frames_and_seqs(&msgs, talker, to, want_seqs.then_some(&mut seqs)).unwrap_or_else(|e| die(&e));
    let mut tocs: Vec<u8> = frames.iter().map(|f| f[0]).collect();
    tocs.sort_unstable();
    tocs.dedup();
    println!(
        "# knox-loadclient voice-frames: {} frames {} talker {id} in {path}; sequence {first}..{last}, {gaps} steps not +1; {} to {} bytes; TOC bytes {}",
        frames.len(),
        to.map(|c| format!("the relay's client {c} received from")).unwrap_or_else(|| "sent by".into()),
        frames.iter().map(Vec::len).min().unwrap_or(0),
        frames.iter().map(Vec::len).max().unwrap_or(0),
        tocs.iter().map(|t| voice_capture::toc_name(*t)).collect::<Vec<_>>().join(", ")
    );
    if want_seqs {
        // `<sequence> <capture ms>` a message, in the capture's order.
        for (q, ms) in &seqs {
            println!("{q} {ms}");
        }
        return 0;
    }
    for f in &frames {
        println!("{}", wire::hex(f));
    }
    0
}

fn replay_check(args: &[String]) -> i32 {
    use knox_loadclient::replay;
    let path = args.get(2).filter(|a| !a.starts_with("--")).unwrap_or_else(|| die("replay-check needs a capture file"));
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("cannot read {path}: {e}")));
    let client: usize = num(args, "--client", 0);
    let (msgs, undecodable) = if args.iter().any(|a| a == "--messages") {
        (replay::parse_messages(&text), 0)
    } else {
        replay::messages(&replay::parse_log(&text))
    };
    let user = replay::captured_username(&msgs, client).unwrap_or_else(|| "Client1".into());
    let s = replay::replay_server_side(&msgs, client, replay::replay_config(1, &user));
    let c = replay::replay_client_side(&msgs, client);
    print!("{}", replay::report(&s, &c));
    if let Some(out) = arg(args, "--write-fixture") {
        let mut f = String::new();
        f.push_str(&format!(
            "# Whole messages of client {client} (\"{user}\") from a real-server capture ({}),\n\
             # trimmed by replay::fixture_subset: SentChunk bodies cut to the 24-byte part header,\n\
             # bulk types cut to the first few. Format: <ms> <c2s|s2c> <client> <len> <hex>.\n",
            std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("capture")
        ));
        for m in replay::fixture_subset(&msgs, client) {
            replay::write_message_line(&mut f, &m);
        }
        std::fs::write(&out, f).unwrap_or_else(|e| die(&format!("cannot write {out}: {e}")));
        println!("REPLAY | wrote fixture {out}");
    }
    let ok = undecodable == 0
        && s.reached(Phase::InWorld)
        && s.decode_errors() == 0
        && c.in_world
        && c.errors() == 0
        && c.speed_violations == 0;
    println!(
        "REPLAY | {} | {} messages, {undecodable} undecodable datagrams | server side: in world {}, decode errors {} | client side: in world {}, parse errors {}, speed violations {}",
        if ok { "ok" } else { "FAILED" },
        msgs.len(),
        s.reached(Phase::InWorld),
        s.decode_errors(),
        c.in_world,
        c.errors(),
        c.speed_violations
    );
    if ok { 0 } else { 1 }
}

fn witness_capture(args: &[String]) -> i32 {
    use knox_loadclient::{replay, witness};
    let path = args.get(2).filter(|a| !a.starts_with("--")).unwrap_or_else(|| die("witness-capture needs a capture file"));
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("cannot read {path}: {e}")));
    let client: usize = num(args, "--client", 0);
    let (msgs, undecodable) = if args.iter().any(|a| a == "--messages") {
        (replay::parse_messages(&text), 0)
    } else {
        replay::messages(&replay::parse_log(&text))
    };
    let (seen, errors) = witness::from_messages(&msgs, client);
    let mut out = format!(
        "# witness-capture {} client {client}: {} chunks assembled, {undecodable} undecodable datagrams, errors {errors:?}\n",
        std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("capture"),
        seen.len()
    );
    for s in &seen {
        out.push_str(&witness::line(&s.clock, s.ms, s.client, s.round, &s.rec));
    }
    print!("{out}");
    if errors.total() == 0 && undecodable == 0 { 0 } else { 1 }
}

fn witness_compare(args: &[String]) -> i32 {
    use knox_loadclient::witness;
    let mut files: Vec<&String> = Vec::new();
    let mut it = args[2..].iter();
    while let Some(a) = it.next() {
        if a == "--max-heap-mb" {
            it.next();
        } else if !a.starts_with("--") {
            files.push(a);
        }
    }
    if files.is_empty() {
        die("witness-compare needs witness files");
    }
    let mut seen = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap_or_else(|e| die(&format!("cannot read {f}: {e}")));
        seen.extend(witness::parse_lines(&text));
    }
    let c = witness::compare(&seen);
    println!(
        "WITNESS COMPARE | {} sightings in {} files | chunks {} | seen more than once {} | stable {} | changed {} | consecutive pairs: same {}, changed {}",
        seen.len(),
        files.len(),
        c.chunks,
        c.repeated,
        c.stable,
        c.changed.len(),
        c.pairs_same,
        c.pairs_changed
    );
    for ((x, y), pat) in &c.changed {
        println!("WITNESS COMPARE | changed ({x},{y}) {pat}");
    }
    if args.iter().any(|a| a == "--expect-same") && !c.changed.is_empty() { 1 } else { 0 }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Hard heap limit for this process (default 1 GiB): a runaway aborts with a message
    // instead of exhausting the machine's memory.
    let max_heap_mb: i64 = num(&args, "--max-heap-mb", 1024);
    alloc::set_limit_bytes(max_heap_mb << 20);
    let code = match args.get(1).map(|s| s.as_str()) {
        Some("run") => run(&args),
        Some("mock-server") => mock_server(&args),
        Some("raknet-check") => raknet_check(&args),
        Some("raknet-burst") => raknet_burst(&args),
        Some("raknet-serve") => raknet_serve(&args),
        Some("replay-check") => replay_check(&args),
        Some("voice-capture") => voice_capture(&args),
        Some("voice-frames") => voice_frames(&args),
        Some("witness-capture") => witness_capture(&args),
        Some("witness-compare") => witness_compare(&args),
        _ => die("missing subcommand"),
    };
    std::process::exit(code);
}
