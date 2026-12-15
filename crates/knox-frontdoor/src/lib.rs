//! `knox-frontdoor`: one UDP port in front of several Project Zomboid servers.
//!
//! Every client source address (ip:port) gets one upstream UDP socket of its own, opened toward
//! the backend picked for it. Datagrams from the client go out on that socket; datagrams the
//! backend sends to that socket go back to the client from the front door's port. To the backend
//! the client is the upstream socket's address, so a stock RakNet server sees one ordinary peer
//! per client and needs no change. Nothing in a datagram is read or rewritten.
//!
//! - **Sticky:** a client keeps its backend for as long as its mapping lives.
//! - **Idle timeout:** a mapping with no datagram *from the client* for `idle` is dropped and its
//!   socket closed. A client that comes back after that is a new client.
//! - **Pick:** the backend with the fewest live clients (ties to the lowest index), round robin,
//!   or one fixed backend.
//! - **Re-route** (for moving a player to another region's server): `route <upstream-port>
//!   <backend>` on the control socket, or [`Door::route`]. A backend knows a client only by the
//!   upstream socket's port it sees; the door closes that mapping and pins the client to the new
//!   backend, so the client's next datagram (its reconnect, from the same address) opens a new
//!   upstream socket there.
//! - **Threads:** `inbound_threads` receive threads on the front door's port (one socket, read
//!   blocking, or with `inbound_poll` drained without blocking and then a short sleep); one
//!   reaper thread; and for the way back either
//!   - `poll_threads` = 0: one blocking receive thread per upstream socket (small stack), or
//!   - `poll_threads` = K: K threads, each owning a share of the upstream sockets in
//!     non-blocking mode and reading all of them every `poll_period`. A game server sends to all
//!     its clients at once each tick; with a thread per socket that wakes hundreds of threads
//!     together, and they crowd the server's own threads off the cores.
//!
//!   With more than one inbound thread, two datagrams from one client can leave in the other
//!   order, as on any network path; RakNet orders and de-duplicates for itself.
//!
//! Written clean-room from the problem statement; it shares no code with any other relay.

// `deny`, not `forbid`: `forbid` admits no exception, and the conductor allowed one function
// (`priority::raise_this_thread`, the thread-priority call) to be the crate's one `unsafe`.
// Any other `unsafe` here is still a compile error. The binary (`main.rs`) keeps `forbid`.
#![deny(unsafe_code)]

mod priority;
pub mod regions;
mod terminate;

pub use regions::{DynamicBalancer, HandshakeLimiter, PlayerHomeStore, RegionMap, RegionRect};

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Largest UDP payload; every receive buffer is this big so nothing is ever truncated.
pub const MAX_DATAGRAM: usize = 65_536;
/// Stack for each upstream thread: it only holds a pointer to its heap buffer.
const UPSTREAM_STACK: usize = 128 * 1024;
/// How often a blocked receive wakes to look at its stop flags.
const WAKE: Duration = Duration::from_millis(500);

/// How a new client's backend is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// The backend with the fewest live clients; ties go to the lowest index.
    Least,
    /// Each new client to the next backend in turn.
    RoundRobin,
    /// Every client to this backend (an index into `Config::backends`).
    Fixed(usize),
}

impl Rule {
    /// `least`, `rr` (or `round-robin`), or `fixed:N`.
    pub fn parse(s: &str) -> Result<Rule, String> {
        match s {
            "least" => Ok(Rule::Least),
            "rr" | "round-robin" => Ok(Rule::RoundRobin),
            _ => match s.strip_prefix("fixed:") {
                Some(n) => n.parse().map(Rule::Fixed).map_err(|_| format!("bad backend index in rule {s:?}")),
                None => Err(format!("unknown rule {s:?} (least, rr, fixed:N)")),
            },
        }
    }
}

/// What the front door listens on and forwards to.
#[derive(Clone, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub backends: Vec<SocketAddr>,
    pub rule: Rule,
    /// A mapping with no datagram from its client for this long is dropped.
    pub idle: Duration,
    /// New client addresses past this many live mappings are dropped (counted as refused).
    pub max_clients: usize,
    /// Threads receiving on the front door's port (all on the one socket).
    pub inbound_threads: usize,
    /// `Some(p)` (default 250 us): the front door's port is read without blocking: drained, then
    /// a sleep of `p`. `None`: a blocking receive, which the kernel's input thread has to wake
    /// for nearly every datagram; at 1,200 clients x 80 datagrams/s that lost datagrams in 3 of
    /// 6 runs, the drained receive in 0 of 3 (docs/FRONTDOOR.md, "C1").
    pub inbound_poll: Option<Duration>,
    /// The control socket: `route <upstream-port> <backend>`, `stats`, and in terminate mode the
    /// player commands. It moves, detaches and aborts players, so by default it is a Unix socket
    /// only its owner can reach ([`Control`]).
    pub control: Option<Control>,
    /// K > 0: K polling threads (default 2, the measured setup). 0: a blocking thread per
    /// upstream socket (2.7 cores and late server ticks at 2 x 300; docs/FRONTDOOR.md).
    pub poll_threads: usize,
    /// How often a polling thread reads its sockets.
    pub poll_period: Duration,
    /// End RakNet at the door for every client (C2), so a player can be switched to another
    /// server with `switch` on the control socket. Off: the plain relay.
    pub terminate: bool,
    /// Terminate mode only: write one line per Project Zomboid message each way, and per login
    /// step, command and switch, to this file
    /// (for the crossing timeline, `crates/knox-frontdoor/tools/door-view.py`).
    pub trace: Option<std::path::PathBuf>,
    /// Terminate mode only: at a switch, before the new server's first message, tell the client
    /// to drop every zombie it holds (`ZombieDeleteOnClient` for ids 0..=32767), so the new
    /// server's zombies, under that server's own online ids, are the only ones (decision 22).
    pub forget_zombies: bool,
    /// Terminate mode only: the door starts crossings itself at a line, from the client's own
    /// position messages (docs/BORDER.md, decision 11). Off until `border on` on the control
    /// socket.
    pub border: Option<Border>,
    /// Terminate mode only: the door gives each player one slot for every server, and before any
    /// Login reaches a server writes it to `<slot_dir>/<lowercase hex of the UTF-8 username>`
    /// (decimal), for knox-ferric's `KNOX_FERRIC_DOOR_SLOT` (docs/BORDER.md, open 1).
    pub slot_dir: Option<std::path::PathBuf>,
    /// The lowest slot the door gives (players who join a server directly, such as keepers, take
    /// the stock lowest free slots below it).
    pub slot_first: u16,
    /// Raise the priority of the inbound threads and the terminate loop (`priority.rs`). On by
    /// default; a refusal is logged and the door runs on.
    pub raise_priority: bool,
    /// Terminate mode: each server session holds its ACKs up to 10 ms and sends them as one run
    /// of ranges, as the game's own libRakNet does, instead of one ACK datagram per datagram
    /// read (the conductor's decision (c); the load client's `set_coalesce_acks`, r12). On by
    /// default.
    pub coalesce_acks: bool,
    /// Terminate mode: a player's messages from his server go on to his client as soon as that
    /// server's socket is read, not at the end of the pass over every player (the conductor's
    /// step 1 for 6.C; the load client's `RakServer::flush_peer`). On by default.
    pub send_as_you_go: bool,
    /// Terminate mode: each pass reads only the server sockets the kernel reports readable
    /// (`terminate/watch.rs`, level-triggered), not every socket (the conductor's step 2 for
    /// 6.C). On by default.
    pub readiness: bool,
    /// Terminate mode, lever A for 6.C (docs/FRONTDOOR.md, the design note): what players feel
    /// (movement and every other class off the bulk channels) goes on at once; bulk (map and
    /// object data, `engine::is_bulk`) waits in the door and goes on in slices of at most
    /// `bulk_slice` of send work per pass; each server socket is read at most `read_slice`
    /// datagrams per round. On by default.
    pub felt_first: bool,
    /// Terminate mode, lever B for 6.C: each client gets his own socket on the door's port,
    /// connected to him (`terminate/watch.rs`, `shared_socket`); the door sends to him and reads
    /// from him through it, with the server sockets' poller. On by default.
    pub client_sockets: bool,
    pub read_slice: usize,
    pub bulk_slice: Duration,
    /// Lever C: threads that send to clients with their own connected socket (lever B), each
    /// client always through the same one, so his datagrams leave in order. 0: the loop sends.
    pub send_threads: usize,
    /// Lever A's packing: a bulk batch is sent in an order that fills each datagram (unordered
    /// messages fill what the ordered ones, kept in their order, leave).
    pub pack_bulk: bool,
    /// Terminate mode: persist `username -> last_backend` across restarts so returning players
    /// reconnect directly to the region server holding their latest saved character row.
    pub state_file: Option<std::path::PathBuf>,
    /// Per-source-IP maximum new/unconnected datagrams admitted within `handshake_window_ms`
    /// (`0`: disabled). Protects RakNet's peer slots from single-IP handshake floods.
    pub max_handshakes_per_ip: usize,
    pub handshake_window_ms: u64,
    /// Apply `max_handshakes_per_ip` to loopback (`127.0.0.1`) addresses as well (false by
    /// default so local load tests from localhost are not throttled).
    pub rate_limit_loopback: bool,
}

/// Where the control socket listens (checklist F4, decision 34).
///
/// The commands it takes move, detach and abort any player, so anyone who can reach it controls
/// the cluster. Hence:
/// - [`Control::Unix`] is the form to use: a Unix stream socket, one command per connection, the
///   reply then end of stream. [`Door::start`] refuses unless the socket's folder belongs to the
///   user the door runs as and gives group and others no access at all (`chmod 700`); the socket
///   itself is set to 0600. A stale socket left at the path by an earlier run is replaced;
///   anything else there is refused, not removed.
/// - [`Control::Udp`] is opt-in, for tools that cannot use a Unix socket. [`Door::start`]
///   refuses any address that is not loopback. Any local user can still send to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// A Unix stream socket at this path.
    Unix(std::path::PathBuf),
    /// A UDP port on a loopback address.
    Udp(SocketAddr),
}

impl std::fmt::Display for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Control::Unix(p) => write!(f, "unix:{} (owner only)", p.display()),
            Control::Udp(a) => write!(f, "udp:{a} (loopback)"),
        }
    }
}

/// The bound control socket, between [`Door::start`]'s checks and its control thread.
enum Ctl {
    Udp(UdpSocket),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
}

/// A border between backend 0 (west of the line x = `x`) and backend 1 (east of it), in tiles
/// (docs/BORDER.md, "When the door prepares and when it switches").
#[derive(Clone, Debug)]
pub struct Border {
    pub x: f32,
    /// Log in (held at the login queue) on the other server this many tiles before the line.
    pub prepare: f32,
    /// Close that held login when the player is this many tiles back from the line
    /// (`f32::INFINITY`: never).
    pub cancel: f32,
    /// Cross when the player is this many tiles past the line.
    pub hyst: f32,
    /// At most one crossing per player in this many milliseconds.
    pub dwell_ms: u64,
    /// At most this many crossings from one server at once, each counted from the `cross` sent
    /// to the helper until its `go` (the leaving server's save is written). That server writes
    /// leaving players' saves one after another, so crossings started together wait behind each
    /// other: the 11th of a border-on rush waited 182 ms for its save (docs/BORDER.md, the rush).
    /// The rest wait their turn on the server they are on, deepest past the line first. Not used
    /// with `keep_both`, which runs them one at a time already.
    pub at_once: usize,
    /// At most this many held logins opening on one server at once (opened, not yet held at
    /// its login queue), deepest past the line first. At border-on every player in the prepare
    /// band opens one together, and the rush's crossers then waited behind the others' logins
    /// on the new server: go to switch 96-283 ms against about 15 (2026-11-30 19:02Z rush run).
    /// Not used with `keep_both`, which opens them one at a time already.
    pub holds_at_once: usize,
    /// The hand-off helper (`tools/cross-handoff.py --serve`): the door sends it
    /// `cross <player> <from> <to>`, and it does the players.db part (snapshot, `detach-next`,
    /// wait for the save, copy the row, `go`).
    pub helper: SocketAddr,
    /// The test arrangement that keeps online ids in step on stock servers (docs/BORDER.md, step
    /// 2): every player always holds a login on the server it is not on, logins reach each
    /// server one at a time in online-id order, and crossings from one server run one at a time,
    /// each until its re-login there has passed the queue. The prepare and cancel bands are then
    /// not used.
    pub keep_both: bool,
    /// One player list across the servers, and players' movement copied to clients on the
    /// other server within 60 tiles (docs/BORDER.md, open 7). On unless `--border-no-mirror`.
    pub mirror: bool,
    /// Optional 2D multi-region map (`--region-grid` / `--region`). `None` uses the legacy
    /// two-server vertical split along `x = self.x`.
    pub regions: Option<RegionMap>,
    /// Defer switching a player who is currently seated in a vehicle (`VehicleEnter`/`Exit`)
    /// so a driver is never yanked out of a car at a border line (BORDER.md open 4).
    pub defer_vehicle: bool,
    /// Start automatic border crossings immediately at boot instead of waiting for `border on`.
    pub start_on: bool,
    /// Dynamic load-aware sliding border balancer (shifts vertical border toward player hotspots).
    pub rebalance: bool,
}

impl Config {
    pub fn new(listen: SocketAddr, backends: Vec<SocketAddr>) -> Config {
        Config {
            listen,
            backends,
            rule: Rule::Least,
            idle: Duration::from_secs(60),
            max_clients: 4096,
            inbound_threads: 1,
            inbound_poll: Some(Duration::from_micros(250)),
            control: None,
            poll_threads: 2,
            poll_period: Duration::from_millis(1),
            terminate: false,
            trace: None,
            forget_zombies: false,
            border: None,
            slot_dir: None,
            slot_first: 0,
            raise_priority: true,
            coalesce_acks: true,
            send_as_you_go: true,
            readiness: true,
            felt_first: true,
            client_sockets: true,
            read_slice: 16,
            bulk_slice: Duration::from_micros(500),
            send_threads: 3,
            pack_bulk: true,
            state_file: None,
            max_handshakes_per_ip: 64,
            handshake_window_ms: 10_000,
            rate_limit_loopback: false,
        }
    }
}

#[derive(Default)]
struct Counters {
    live: AtomicUsize,
    clients: AtomicU64,
    pkts_up: AtomicU64,
    bytes_up: AtomicU64,
    pkts_down: AtomicU64,
    bytes_down: AtomicU64,
    errors_up: AtomicU64,
    errors_down: AtomicU64,
}

/// One backend's counters at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendSnapshot {
    pub addr: Option<SocketAddr>,
    /// Clients mapped to it now.
    pub live: usize,
    /// Clients ever mapped to it.
    pub clients: u64,
    /// Client to backend.
    pub pkts_up: u64,
    pub bytes_up: u64,
    /// Backend to client.
    pub pkts_down: u64,
    pub bytes_down: u64,
    /// Send failures toward the backend, and receive or send failures on the way back.
    pub errors_up: u64,
    pub errors_down: u64,
}

/// The whole front door at one moment.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub uptime: Duration,
    pub backends: Vec<BackendSnapshot>,
    pub live: usize,
    pub reaped: u64,
    pub rerouted: u64,
    pub refused: u64,
    pub open_errors: u64,
    pub recv_errors: u64,
    /// Threads receiving from upstream sockets: one per socket (they end within `WAKE` of
    /// their mapping's end), or the polling threads.
    pub upstream_threads: usize,
    /// Upstream sockets still open.
    pub upstream_sockets: usize,
}

impl Snapshot {
    /// The front door's report line.
    pub fn line(&self) -> String {
        let mut s = format!(
            "KNOX FRONTDOOR | t={}s | clients live={} reaped={} rerouted={} refused={} open_errors={} recv_errors={} | upstream threads={} sockets={}",
            self.uptime.as_secs(),
            self.live,
            self.reaped,
            self.rerouted,
            self.refused,
            self.open_errors,
            self.recv_errors,
            self.upstream_threads,
            self.upstream_sockets
        );
        for (i, b) in self.backends.iter().enumerate() {
            let addr = b.addr.map(|a| a.to_string()).unwrap_or_default();
            s.push_str(&format!(
                " | b{i} {addr} live={} clients={} up={}/{}B down={}/{}B errors up={} down={}",
                b.live, b.clients, b.pkts_up, b.bytes_up, b.pkts_down, b.bytes_down, b.errors_up, b.errors_down
            ));
        }
        s
    }
}

struct Mapping {
    client: SocketAddr,
    backend: usize,
    up: UdpSocket,
    /// The upstream socket's local port: how the backend sees this client.
    up_port: u16,
    last_from_client_ms: AtomicU64,
    closed: AtomicBool,
    open_sockets: Arc<AtomicUsize>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.open_sockets.fetch_sub(1, Relaxed);
    }
}

struct Shared {
    cfg: Config,
    listen: UdpSocket,
    start: Instant,
    stop: AtomicBool,
    map: Mutex<HashMap<SocketAddr, Arc<Mapping>>>,
    /// Clients re-routed and not yet back: their next mapping goes to this backend.
    pins: Mutex<HashMap<SocketAddr, usize>>,
    backends: Vec<Counters>,
    rr: AtomicUsize,
    reaped: AtomicU64,
    rerouted: AtomicU64,
    refused: AtomicU64,
    open_errors: AtomicU64,
    recv_errors: AtomicU64,
    upstream_threads: AtomicUsize,
    open_sockets: Arc<AtomicUsize>,
    /// Polling mode: new mappings wait here for their polling thread.
    inboxes: Vec<Mutex<Vec<Arc<Mapping>>>>,
    next_inbox: AtomicUsize,
    /// Terminate mode: the channel to the terminator thread, its commands, and its player count.
    term_tx: Option<mpsc::Sender<terminate::Inbound>>,
    cmd_tx: Option<mpsc::Sender<terminate::Cmd>>,
    term_live: AtomicUsize,
}

/// A running front door. Dropping it does not stop it; call [`Door::stop`].
pub struct Door {
    sh: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Door {
    /// Binds the listen port and starts forwarding.
    pub fn start(cfg: Config) -> io::Result<Door> {
        if cfg.backends.is_empty() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "no backends"));
        }
        if cfg.terminate && !cfg!(feature = "terminate") {
            return Err(io::Error::new(ErrorKind::Unsupported, "terminate mode needs the door built with --features terminate"));
        }
        if let Rule::Fixed(i) = cfg.rule {
            if i >= cfg.backends.len() {
                return Err(io::Error::new(ErrorKind::InvalidInput, format!("rule fixed:{i} but only {} backend(s)", cfg.backends.len())));
            }
        }
        // The control socket is bound first: a refusal there must leave no threads running.
        let ctl = match cfg.control.clone() {
            Some(Control::Udp(addr)) => {
                if !addr.ip().is_loopback() {
                    return Err(io::Error::new(ErrorKind::InvalidInput, format!("control socket {addr}: a UDP control port must be on a loopback address (decision 34)")));
                }
                let u = UdpSocket::bind(addr)?;
                u.set_read_timeout(Some(WAKE))?;
                Some(Ctl::Udp(u))
            }
            #[cfg(unix)]
            Some(Control::Unix(path)) => Some(Ctl::Unix(bind_owner_only(&path)?)),
            #[cfg(not(unix))]
            Some(Control::Unix(path)) => {
                return Err(io::Error::new(ErrorKind::Unsupported, format!("control socket {}: Unix sockets are not available here; use a loopback UDP port", path.display())));
            }
            None => None,
        };
        let mut threads = Vec::new();
        #[cfg(feature = "terminate")]
        let listen = if cfg.terminate && cfg.client_sockets { terminate::bind_shared(cfg.listen)? } else { UdpSocket::bind(cfg.listen)? };
        #[cfg(not(feature = "terminate"))]
        let listen = UdpSocket::bind(cfg.listen)?;
        // Measurement build only: the kernel stamps each client datagram with its arrival time.
        #[cfg(feature = "socket-time")]
        terminate::stamp::enable(&listen)?;
        listen.set_read_timeout(Some(WAKE))?;
        if cfg.inbound_poll.is_some() {
            listen.set_nonblocking(true)?;
        }
        let backends = cfg.backends.iter().map(|_| Counters::default()).collect();
        let cfg_poll = cfg.poll_threads;
        let (term_tx, term_rx, cmd_tx, cmd_rx) = if cfg.terminate {
            let (t, r) = mpsc::channel();
            let (c, cr) = mpsc::channel();
            (Some(t), Some(r), Some(c), Some(cr))
        } else {
            (None, None, None, None)
        };
        let sh = Arc::new(Shared {
            cfg,
            listen,
            start: Instant::now(),
            stop: AtomicBool::new(false),
            map: Mutex::new(HashMap::new()),
            pins: Mutex::new(HashMap::new()),
            backends,
            rr: AtomicUsize::new(0),
            reaped: AtomicU64::new(0),
            rerouted: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            open_errors: AtomicU64::new(0),
            recv_errors: AtomicU64::new(0),
            upstream_threads: AtomicUsize::new(0),
            open_sockets: Arc::new(AtomicUsize::new(0)),
            inboxes: (0..cfg_poll).map(|_| Mutex::new(Vec::new())).collect(),
            next_inbox: AtomicUsize::new(0),
            term_tx,
            cmd_tx,
            term_live: AtomicUsize::new(0),
        });
        if let (Some(rx), Some(cmds)) = (term_rx, cmd_rx) {
            #[cfg(feature = "terminate")]
            {
                let t = terminate::Terminator::new(sh.clone())?;
                threads.push(thread::Builder::new().name("frontdoor-terminate".into()).spawn(move || t.run(rx, cmds))?);
            }
            #[cfg(not(feature = "terminate"))]
            let _ = (rx, cmds);
        }
        for i in 0..sh.cfg.inbound_threads.max(1) {
            let sh = sh.clone();
            threads.push(thread::Builder::new().name(format!("frontdoor-in-{i}")).spawn(move || sh.inbound())?);
        }
        let reaper = {
            let sh = sh.clone();
            thread::Builder::new().name("frontdoor-reaper".into()).spawn(move || sh.reaper())?
        };
        threads.push(reaper);
        for k in 0..sh.cfg.poll_threads {
            let sh2 = sh.clone();
            sh.upstream_threads.fetch_add(1, Relaxed);
            threads.push(thread::Builder::new().name(format!("frontdoor-poll-{k}")).spawn(move || sh2.poller(k))?);
        }
        if let Some(ctl) = ctl {
            let sh = sh.clone();
            threads.push(thread::Builder::new().name("frontdoor-control".into()).spawn(move || match ctl {
                Ctl::Udp(u) => sh.control(&u),
                #[cfg(unix)]
                Ctl::Unix(l) => sh.control_unix(&l),
            })?);
        }
        Ok(Door { sh, threads })
    }

    /// The address actually bound (useful with port 0).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sh.listen.local_addr()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.sh.snapshot()
    }

    /// Sends the client that `backend`s see as upstream port `upstream_port` to backend
    /// `to` from its next datagram on. Returns that client's address.
    pub fn route(&self, upstream_port: u16, to: usize) -> Result<SocketAddr, String> {
        self.sh.route(upstream_port, to)
    }

    /// Stops forwarding; returns once the listen and reaper threads have ended. Upstream
    /// threads end on their own within half a second.
    pub fn stop(self) {
        self.sh.stop.store(true, Relaxed);
        // A Unix control socket's accept blocks: one connection wakes it to see the stop.
        #[cfg(unix)]
        if let Some(Control::Unix(path)) = &self.sh.cfg.control {
            let _ = std::os::unix::net::UnixStream::connect(path);
        }
        for t in self.threads {
            let _ = t.join();
        }
        #[cfg(unix)]
        if let Some(Control::Unix(path)) = &self.sh.cfg.control {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Binds the Unix control socket, owner-only, or says why not (see [`Control`]). Only the
/// socket's own folder is checked, not the folders above it.
#[cfg(unix)]
fn bind_owner_only(path: &std::path::Path) -> io::Result<std::os::unix::net::UnixListener> {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let refuse = |why: String| io::Error::new(ErrorKind::PermissionDenied, format!("control socket {}: {why}", path.display()));
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    let dm = fs::symlink_metadata(dir).map_err(|e| refuse(format!("its folder {}: {e}", dir.display())))?;
    if !dm.is_dir() {
        return Err(refuse(format!("{} is not a folder (a link to one is refused too)", dir.display())));
    }
    if dm.mode() & 0o077 != 0 {
        return Err(refuse(format!("its folder {} has mode {:o}; it must give group and others no access (chmod 700)", dir.display(), dm.mode() & 0o777)));
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => fs::remove_file(path).map_err(|e| refuse(format!("cannot replace the stale socket there: {e}")))?,
        Ok(_) => return Err(refuse("something other than a socket is there; it is left alone".into())),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(refuse(e.to_string())),
    }
    let l = std::os::unix::net::UnixListener::bind(path).map_err(|e| refuse(format!("bind: {e}")))?;
    let ok = fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| refuse(format!("chmod 600: {e}")))
        .and_then(|()| fs::symlink_metadata(path).map_err(|e| refuse(e.to_string())))
        .and_then(|sm| {
            // The socket is made by the user the door runs as: its folder must be that user's.
            if sm.uid() == dm.uid() { Ok(()) } else { Err(refuse(format!("its folder belongs to uid {} and the door runs as uid {}", dm.uid(), sm.uid()))) }
        });
    match ok {
        Ok(()) => Ok(l),
        Err(e) => {
            let _ = fs::remove_file(path);
            Err(e)
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

fn open_upstream(backend: SocketAddr) -> io::Result<UdpSocket> {
    let any: SocketAddr = if backend.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = UdpSocket::bind(any)?;
    s.connect(backend)?;
    s.set_read_timeout(Some(WAKE))?;
    Ok(s)
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SocketAddr, Arc<Mapping>>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Called with the map locked, so `live` cannot change underneath it.
    fn pick(&self) -> usize {
        let n = self.backends.len();
        match self.cfg.rule {
            Rule::Fixed(i) => i,
            Rule::RoundRobin => self.rr.fetch_add(1, Relaxed) % n,
            Rule::Least => (0..n).min_by_key(|&i| (self.backends[i].live.load(Relaxed), i)).unwrap_or(0),
        }
    }

    fn mapping_for(self: &Arc<Self>, client: SocketAddr) -> Option<Arc<Mapping>> {
        let mut map = self.lock();
        if let Some(m) = map.get(&client) {
            return Some(m.clone());
        }
        if map.len() >= self.cfg.max_clients {
            self.refused.fetch_add(1, Relaxed);
            return None;
        }
        let pinned = self.pins.lock().unwrap_or_else(|p| p.into_inner()).remove(&client);
        let backend = pinned.unwrap_or_else(|| self.pick());
        let up = match open_upstream(self.cfg.backends[backend]) {
            Ok(s) => s,
            Err(_) => {
                self.open_errors.fetch_add(1, Relaxed);
                return None;
            }
        };
        let up_port = up.local_addr().map(|a| a.port()).unwrap_or(0);
        if self.cfg.poll_threads > 0 && up.set_nonblocking(true).is_err() {
            self.open_errors.fetch_add(1, Relaxed);
            return None;
        }
        self.open_sockets.fetch_add(1, Relaxed);
        let m = Arc::new(Mapping {
            client,
            backend,
            up,
            up_port,
            last_from_client_ms: AtomicU64::new(self.now_ms()),
            closed: AtomicBool::new(false),
            open_sockets: self.open_sockets.clone(),
        });
        if self.cfg.poll_threads > 0 {
            let k = self.next_inbox.fetch_add(1, Relaxed) % self.cfg.poll_threads;
            self.inboxes[k].lock().unwrap_or_else(|p| p.into_inner()).push(m.clone());
        } else {
            self.upstream_threads.fetch_add(1, Relaxed);
            let spawned = {
                let (sh, m) = (self.clone(), m.clone());
                thread::Builder::new()
                    .name(format!("frontdoor-up-{client}"))
                    .stack_size(UPSTREAM_STACK)
                    .spawn(move || sh.upstream(&m))
            };
            if spawned.is_err() {
                self.upstream_threads.fetch_sub(1, Relaxed);
                self.open_errors.fetch_add(1, Relaxed);
                return None;
            }
        }
        let c = &self.backends[backend];
        c.live.fetch_add(1, Relaxed);
        c.clients.fetch_add(1, Relaxed);
        map.insert(client, m.clone());
        Some(m)
    }

    /// The front door's port: client to backend.
    fn inbound(self: &Arc<Self>) {
        priority::raise_and_log(self.cfg.raise_priority);
        let mut buf = vec![0u8; MAX_DATAGRAM];
        while !self.stop.load(Relaxed) {
            // The measurement build reads with the kernel's receive time as well.
            #[cfg(feature = "socket-time")]
            let got = match terminate::stamp::recv_from(&self.listen, &mut buf) {
                Ok((n, Some(from), w)) => Ok((n, SocketAddr::V4(from), w)),
                Ok((_, None, _)) => continue, // not IPv4: the terminator takes only IPv4
                Err(e) => Err(e),
            };
            #[cfg(not(feature = "socket-time"))]
            let got = self.listen.recv_from(&mut buf).map(|(n, from)| (n, from, None::<Duration>));
            let (n, client, waited) = match got {
                Ok(v) => v,
                Err(e) if e.kind() == ErrorKind::WouldBlock && self.cfg.inbound_poll.is_some() => {
                    thread::sleep(self.cfg.inbound_poll.unwrap_or(WAKE));
                    continue;
                }
                Err(e) if is_timeout(&e) => continue,
                Err(_) => {
                    // A connection-refused report or similar: count it and carry on.
                    self.recv_errors.fetch_add(1, Relaxed);
                    continue;
                }
            };
            if let Some(tx) = &self.term_tx {
                if let SocketAddr::V4(from) = client {
                    #[cfg(not(feature = "socket-time"))]
                    let _ = waited; // always None without the measurement build
                    let _ = tx.send(terminate::Inbound {
                        from,
                        data: buf[..n].to_vec(),
                        at: Instant::now(),
                        #[cfg(feature = "socket-time")]
                        waited,
                    });
                }
                continue;
            }
            let Some(m) = self.mapping_for(client) else { continue };
            m.last_from_client_ms.store(self.now_ms(), Relaxed);
            let c = &self.backends[m.backend];
            match m.up.send(&buf[..n]) {
                Ok(_) => {
                    c.pkts_up.fetch_add(1, Relaxed);
                    c.bytes_up.fetch_add(n as u64, Relaxed);
                }
                Err(_) => {
                    c.errors_up.fetch_add(1, Relaxed);
                }
            }
        }
    }

    /// One upstream socket: backend to client, out of the front door's port.
    fn upstream(&self, m: &Mapping) {
        let mut buf = vec![0u8; MAX_DATAGRAM];
        let c = &self.backends[m.backend];
        while !m.closed.load(Relaxed) && !self.stop.load(Relaxed) {
            match m.up.recv(&mut buf) {
                Ok(n) => match self.listen.send_to(&buf[..n], m.client) {
                    Ok(_) => {
                        c.pkts_down.fetch_add(1, Relaxed);
                        c.bytes_down.fetch_add(n as u64, Relaxed);
                    }
                    Err(_) => {
                        c.errors_down.fetch_add(1, Relaxed);
                    }
                },
                Err(e) if is_timeout(&e) => {}
                Err(_) => {
                    // The backend's port is closed (ICMP unreachable on a connected socket).
                    c.errors_down.fetch_add(1, Relaxed);
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        self.upstream_threads.fetch_sub(1, Relaxed);
    }

    /// Polling thread `k`: every `poll_period`, read every one of its upstream sockets dry.
    fn poller(&self, k: usize) {
        let mut mine: Vec<Arc<Mapping>> = Vec::new();
        let mut buf = vec![0u8; MAX_DATAGRAM];
        let period = self.cfg.poll_period;
        while !self.stop.load(Relaxed) {
            let t0 = Instant::now();
            {
                let mut inbox = self.inboxes[k].lock().unwrap_or_else(|p| p.into_inner());
                if !inbox.is_empty() {
                    mine.append(&mut inbox);
                }
            }
            mine.retain(|m| !m.closed.load(Relaxed));
            for m in &mine {
                let c = &self.backends[m.backend];
                loop {
                    match m.up.recv(&mut buf) {
                        Ok(n) => match self.listen.send_to(&buf[..n], m.client) {
                            Ok(_) => {
                                c.pkts_down.fetch_add(1, Relaxed);
                                c.bytes_down.fetch_add(n as u64, Relaxed);
                            }
                            Err(_) => {
                                c.errors_down.fetch_add(1, Relaxed);
                            }
                        },
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => {
                            // The backend's port is closed (ICMP unreachable on a connected socket).
                            c.errors_down.fetch_add(1, Relaxed);
                            break;
                        }
                    }
                }
            }
            let spent = t0.elapsed();
            if spent < period {
                thread::sleep(period - spent);
            }
        }
        self.upstream_threads.fetch_sub(1, Relaxed);
    }

    fn route(&self, upstream_port: u16, to: usize) -> Result<SocketAddr, String> {
        if to >= self.backends.len() {
            return Err(format!("no backend {to} (there are {})", self.backends.len()));
        }
        let mut map = self.lock();
        let client = map.values().find(|m| m.up_port == upstream_port).map(|m| m.client);
        let Some(client) = client else {
            return Err(format!("no live client behind upstream port {upstream_port}"));
        };
        if let Some(m) = map.remove(&client) {
            m.closed.store(true, Relaxed);
            self.backends[m.backend].live.fetch_sub(1, Relaxed);
        }
        self.pins.lock().unwrap_or_else(|p| p.into_inner()).insert(client, to);
        self.rerouted.fetch_add(1, Relaxed);
        Ok(client)
    }

    /// The control socket: one command per datagram, one reply. Each command is answered on a
    /// thread of its own, so one that waits (`detach-next` waits up to 1 s for the server's next
    /// message) does not hold up the others: at the border many crossings run at once, and
    /// answered in turn they queued up to 5.4 s behind each other (19:37Z).
    fn control(&self, ctl: &UdpSocket) {
        let mut buf = [0u8; 512];
        thread::scope(|sc| {
            while !self.stop.load(Relaxed) {
                let Ok((n, from)) = ctl.recv_from(&mut buf) else { continue };
                let cmd = String::from_utf8_lossy(&buf[..n]).into_owned();
                sc.spawn(move || {
                    for piece in reply_pieces(&self.control_reply(&cmd)) {
                        let _ = ctl.send_to(piece.as_bytes(), from);
                    }
                });
            }
        });
    }

    /// The Unix control socket: one command per connection (up to a line end or the end of
    /// stream, at most 4 KiB), the whole reply, then the end of stream. As on UDP, each connection
    /// is answered on a thread of its own.
    #[cfg(unix)]
    fn control_unix(&self, l: &std::os::unix::net::UnixListener) {
        use std::io::{Read, Write};
        thread::scope(|sc| {
            for conn in l.incoming() {
                if self.stop.load(Relaxed) {
                    break;
                }
                let Ok(mut c) = conn else {
                    thread::sleep(Duration::from_millis(10)); // e.g. out of file descriptors
                    continue;
                };
                sc.spawn(move || {
                    let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = c.set_write_timeout(Some(Duration::from_secs(2)));
                    let (mut cmd, mut chunk) = (Vec::with_capacity(128), [0u8; 512]);
                    while let Ok(n @ 1..) = c.read(&mut chunk) {
                        cmd.extend_from_slice(&chunk[..n]);
                        if cmd.contains(&b'\n') || cmd.len() >= 4096 {
                            break;
                        }
                    }
                    let cmd = String::from_utf8_lossy(&cmd);
                    let _ = c.write_all(self.control_reply(cmd.lines().next().unwrap_or("")).as_bytes());
                });
            }
        });
    }

    fn control_reply(&self, cmd: &str) -> String {
        {
            let words: Vec<&str> = cmd.split_whitespace().collect();
            match words.as_slice() {
                ["route", port, to] => match (port.parse(), to.parse()) {
                    (Ok(port), Ok(to)) => match self.route(port, to) {
                        Ok(client) => format!("ok {client} -> backend {to}"),
                        Err(e) => format!("error {e}"),
                    },
                    _ => "error usage: route <upstream-port> <backend>".to_string(),
                },
                ["stats"] => self.snapshot().line(),
                ["players"] => self.ask(terminate::Cmd::Players),
                ["switch", who, to] => match to.parse() {
                    Ok(to) => self.ask(|reply| terminate::Cmd::Switch { who: who.to_string(), to, hold: false, reply }),
                    Err(_) => "error usage: switch <player> <backend>".to_string(),
                },
                ["prepare", who, to] => match to.parse() {
                    Ok(to) => self.ask(|reply| terminate::Cmd::Switch { who: who.to_string(), to, hold: true, reply }),
                    Err(_) => "error usage: prepare <player> <backend>".to_string(),
                },
                ["go", who] => self.ask(|reply| terminate::Cmd::Go { who: who.to_string(), reply }),
                ["detach", who] => self.ask(|reply| terminate::Cmd::Detach { who: who.to_string(), on_next: false, reply }),
                ["detach-next", who] => self.ask(|reply| terminate::Cmd::Detach { who: who.to_string(), on_next: true, reply }),
                ["reset-gaps"] => self.ask(terminate::Cmd::ResetGaps),
                ["border", "on"] => self.ask(|reply| terminate::Cmd::Border { on: true, reply }),
                ["border", "off"] => self.ask(|reply| terminate::Cmd::Border { on: false, reply }),
                ["abort", who] => self.ask(|reply| terminate::Cmd::Abort { who: who.to_string(), reply }),
                ["latency"] => self.ask(|reply| terminate::Cmd::Latency { reset: false, reply }),
                ["latency", "reset"] => self.ask(|reply| terminate::Cmd::Latency { reset: true, reply }),
                ["where", who] => self.ask(|reply| terminate::Cmd::Where { who: who.to_string(), reply }),
                ["set-backend", who, to] => match to.parse::<usize>() {
                    Ok(to) => self.ask(|reply| terminate::Cmd::SetBackend { who: who.to_string(), to, reply }),
                    Err(_) => "error usage: set-backend <username> <backend>".into(),
                },
                ["border-status"] => self.ask(terminate::Cmd::BorderStatus),
                ["set-border", x_str] => match x_str.parse::<f32>() {
                    Ok(x) if x.is_finite() => self.ask(|reply| terminate::Cmd::SetBorder { x, reply }),
                    _ => "error usage: set-border <tile-x>".into(),
                },
                _ => "error commands: route <upstream-port> <backend> | stats | players | switch <player> <backend> | prepare <player> <backend> | go <player> | detach <player> | detach-next <player> | reset-gaps | border on|off | border-status | set-border <x> | abort <player> | latency [reset] | where <username> | set-backend <username> <backend>".to_string(),
            }
        }
    }

    /// A command for the terminator thread, and its answer.
    fn ask(&self, make: impl FnOnce(mpsc::Sender<String>) -> terminate::Cmd) -> String {
        let Some(tx) = &self.cmd_tx else { return "error the door is not terminating (start it with --terminate)".to_string() };
        let (reply, answer) = mpsc::channel();
        if tx.send(make(reply)).is_err() {
            return "error the terminator has stopped".to_string();
        }
        answer.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|_| "error no answer from the terminator".to_string())
    }

    fn reap(&self) {
        let now = self.now_ms();
        let idle = self.cfg.idle.as_millis() as u64;
        self.lock().retain(|_, m| {
            if now.saturating_sub(m.last_from_client_ms.load(Relaxed)) <= idle {
                return true;
            }
            m.closed.store(true, Relaxed);
            self.backends[m.backend].live.fetch_sub(1, Relaxed);
            self.reaped.fetch_add(1, Relaxed);
            false
        });
    }

    fn reaper(&self) {
        let every = (self.cfg.idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
        while !self.stop.load(Relaxed) {
            thread::sleep(every);
            self.reap();
        }
        // Stopping: close every mapping so the upstream threads end.
        let mut map = self.lock();
        for m in map.values() {
            m.closed.store(true, Relaxed);
            self.backends[m.backend].live.fetch_sub(1, Relaxed);
        }
        map.clear();
    }

    fn snapshot(&self) -> Snapshot {
        let live = self.lock().len() + self.term_live.load(Relaxed);
        Snapshot {
            uptime: self.start.elapsed(),
            backends: self
                .backends
                .iter()
                .zip(&self.cfg.backends)
                .map(|(c, a)| BackendSnapshot {
                    addr: Some(*a),
                    live: c.live.load(Relaxed),
                    clients: c.clients.load(Relaxed),
                    pkts_up: c.pkts_up.load(Relaxed),
                    bytes_up: c.bytes_up.load(Relaxed),
                    pkts_down: c.pkts_down.load(Relaxed),
                    bytes_down: c.bytes_down.load(Relaxed),
                    errors_up: c.errors_up.load(Relaxed),
                    errors_down: c.errors_down.load(Relaxed),
                })
                .collect(),
            live,
            reaped: self.reaped.load(Relaxed),
            rerouted: self.rerouted.load(Relaxed),
            refused: self.refused.load(Relaxed),
            open_errors: self.open_errors.load(Relaxed),
            recv_errors: self.recv_errors.load(Relaxed),
            upstream_threads: self.upstream_threads.load(Relaxed),
            upstream_sockets: self.open_sockets.load(Relaxed),
        }
    }
}

/// The longest control reply sent as one datagram. macOS caps a UDP datagram at 9,216 bytes
/// (`net.inet.udp.maxdgram`), and `players` with 36 players holding a login on each server is
/// about 11 KB: the send failed, and the border runs' end snapshot read "no reply" (20:20Z).
const CTL_PIECE: usize = 8000;

/// A control reply in datagrams of at most `CTL_PIECE` bytes, split at line ends. Every piece
/// but the last ends with a line `more`, so a reader keeps reading until a piece without it. A
/// single line longer than a piece is cut.
fn reply_pieces(reply: &str) -> Vec<String> {
    const MORE: &str = "more";
    if reply.len() <= CTL_PIECE {
        return vec![reply.to_string()];
    }
    let room = CTL_PIECE - MORE.len() - 1;
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in reply.split_inclusive('\n') {
        let line = if line.len() > room {
            let mut end = room;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            &line[..end]
        } else {
            line
        };
        if cur.len() + line.len() > room {
            if !cur.ends_with('\n') {
                cur.push('\n');
            }
            cur.push_str(MORE);
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(line);
    }
    out.push(cur);
    out
}

#[cfg(test)]
mod reply_tests {
    use super::{reply_pieces, CTL_PIECE};

    #[test]
    fn a_short_reply_is_one_piece() {
        assert_eq!(reply_pieces("ok border on for 36 player(s)"), vec!["ok border on for 36 player(s)".to_string()]);
    }

    #[test]
    fn a_long_reply_comes_back_whole_from_its_pieces() {
        let reply: String = (0..40).map(|i| format!("player Walk{i} | client 127.0.0.1:{} | {}\n", 60000 + i, "x".repeat(280))).collect();
        let pieces = reply_pieces(&reply);
        assert!(pieces.len() >= 2);
        let mut back = String::new();
        for (i, p) in pieces.iter().enumerate() {
            assert!(p.len() <= CTL_PIECE, "piece {i} is {} bytes", p.len());
            if i + 1 < pieces.len() {
                assert!(p.ends_with("\nmore"));
                back.push_str(&p[..p.len() - "more".len()]);
            } else {
                assert!(!p.ends_with("\nmore"));
                back.push_str(p);
            }
        }
        assert_eq!(back, reply);
    }

    #[test]
    fn a_line_longer_than_a_piece_is_cut() {
        let reply = format!("{}\nend", "é".repeat(CTL_PIECE));
        for p in reply_pieces(&reply) {
            assert!(p.len() <= CTL_PIECE);
        }
    }
}
