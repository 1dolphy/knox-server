//! `knox-frontdoor`: the command line.
//!
//! ```text
//! knox-frontdoor --listen 127.0.0.1:27600 --backend 127.0.0.1:27602 --backend 127.0.0.1:27604
//!     [--rule least|rr|fixed:N] [--idle-s 60] [--report-s 10] [--seconds 0] [--max-clients 4096]
//! ```
//! Prints one `KNOX FRONTDOOR | ...` line every `--report-s` seconds and one at the end
//! (`--seconds` 0 runs until killed).

#![forbid(unsafe_code)]

use knox_frontdoor::{Config, Control, Door, Rule};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: knox-frontdoor --listen HOST:PORT --backend HOST:PORT [--backend HOST:PORT ...]
    [--rule least|rr|fixed:N]  pick for a new client: fewest live clients (default), round robin, one backend
    [--idle-s S]               drop a mapping after S seconds with no datagram from its client (default 60)
    [--report-s S]             report line period (default 10)
    [--seconds S]              stop after S seconds (default 0: run until killed)
    [--max-clients N]          live mappings at most (default 4096)
    [--in-threads N]           threads receiving on the listen port (default 1)
    [--control PATH]           control socket, a Unix socket only its owner can reach: PATH's folder
                               must be yours and chmod 700 (`route <upstream-port> <backend>`, `stats`)
    [--control-udp HOST:PORT]  opt-in: the control socket on a UDP port instead; loopback only, and
                               any local user can send to it
    [--poll-threads K]         K threads polling the upstream sockets (default 2); 0: a blocking thread per socket
    [--poll-us U]              polling period in microseconds (default 1000; with --terminate 250)
    [--in-poll-us U]           read the listen port without blocking: drain, then sleep U us (default 250; 0: blocking)
    [--terminate]              end RakNet at the door for every client, so `switch <player> <backend>`
                               on the control socket moves a player to another server with no disconnect
    [--trace FILE]             with --terminate: one line per PZ message each way, login step, command
                               and switch, in microseconds from the door's start (crates/knox-frontdoor/tools/door-view.py)
    [--switch-forget-zombies]  with --terminate: at a switch, the client drops every zombie it holds
                               (ZombieDeleteOnClient), so the new server's zombies are the only ones
    [--border X]               with --terminate and two backends: the door crosses players itself at the
                               line x = X (backend 0 west, 1 east), from their PlayerUpdate positions,
                               once `border on` is sent to the control socket (docs/BORDER.md)
    [--region-grid X;Y]        with --terminate and N backends: 2D grid of region servers split along
                               comma-separated X and Y tile lines (e.g. `7400;6000` for a 2x2 quad)
    [--region B:X0,Y0,X1,Y1]   repeatable: explicit 2D tile rectangle for backend B (-inf/inf allowed)
    [--border-start-on]        start automatic border crossings immediately at boot (no `border on` needed)
    [--no-border-defer-vehicle] allow border switches while seated in a vehicle (default: defer while seated)
    [--state-file PATH]        persist returning players' username -> last backend across restarts
    [--max-handshakes-per-ip N] max new unconnected handshakes per source IP per 10s (default 64; 0: off)
    [--border-helper HOST:PORT] the hand-off helper (tools/cross-handoff.py --serve); needed with --border
    [--border-prepare T]       log in, held, on the other server T tiles before the line (default 6)
    [--border-cancel T|never]  close that held login T tiles back from the line (default 10)
    [--border-hyst T]          cross T tiles past the line (default 3)
    [--border-dwell-ms MS]     at most one crossing per player per MS (default 2000)
    [--border-at-once N]       at most N crossings from one server before its save is written (default 1)
    [--border-holds-at-once N] at most N held logins opening on one server at once (default 4)
    [--border-keep-both]       the test arrangement keeping online ids in step on stock servers
    [--border-no-mirror]       players on the other server stay invisible (docs/BORDER.md, open 7)
    [--no-readiness]           terminate mode: try a read on every server socket every pass (by
                               default only the sockets the kernel reports readable are read)
    [--no-client-sockets]      terminate mode: send to and read from every client on the one front
                               socket (by default each client gets his own socket on the door's
                               port, connected to him; docs/FRONTDOOR.md, lever B)
    [--no-felt-first]          terminate mode: send bulk (map and object data) in arrival order with
                               the rest (by default what players feel goes first and bulk follows
                               in slices; docs/FRONTDOOR.md, lever A)
    [--read-slice N]           terminate mode: read at most N datagrams per server socket per round
                               (default 16; with felt-first only)
    [--send-threads N]         terminate mode: N threads send to clients with their own socket
                               (default 3; 0: the loop sends)
    [--no-pack-bulk]           terminate mode: send bulk in arrival order, not packed to fill datagrams
    [--bulk-slice-us US]       terminate mode: at most US us of bulk sending per pass (default 500;
                               with felt-first only)
    [--no-send-as-you-go]      terminate mode: send the clients what their servers sent only at the
                               end of each pass over every player (by default each player's go on
                               to his client as soon as his server's socket is read)
    [--no-coalesce-acks]       terminate mode: ACK each server datagram at once, in a datagram of its
                               own (by default ACKs are held up to 10 ms and sent as one run of
                               ranges, as the game's own RakNet does)
    [--no-raise-priority]      leave the inbound threads and the terminate loop at their usual
                               priority (by default they ask for a raise: src/priority.rs)
                               (docs/BORDER.md, step 2)
    [--slot-dir DIR]           with --terminate: give each player one slot on every server, written to
                               DIR/<hex username> before each Login (knox-ferric KNOX_FERRIC_DOOR_SLOT)
    [--slot-first N]           the lowest slot the door gives (default 0)";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("knox-frontdoor: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut listen: Option<SocketAddr> = None;
    let mut backends = Vec::new();
    let mut rule = Rule::Least;
    let mut idle_s = 60.0f64;
    let mut report_s = 10.0f64;
    let mut seconds = 0.0f64;
    let mut max_clients = 4096usize;
    let mut in_threads = 1usize;
    let mut control: Option<Control> = None;
    let mut poll_threads = 2usize;
    let mut poll_us: Option<u64> = None;
    let mut in_poll_us = 250u64;
    let mut terminate = false;
    let mut trace: Option<std::path::PathBuf> = None;
    let mut forget_zombies = false;
    let mut border_x: Option<f32> = None;
    let mut region_grid: Option<knox_frontdoor::RegionMap> = None;
    let mut region_rects: Vec<knox_frontdoor::RegionRect> = Vec::new();
    let mut border_start_on = false;
    let mut border_defer_vehicle = true;
    let mut border_rebalance = false;
    let mut state_file: Option<std::path::PathBuf> = None;
    let mut max_handshakes_per_ip = 64usize;
    let mut border_helper: Option<SocketAddr> = None;
    let (mut border_prepare, mut border_cancel, mut border_hyst, mut border_dwell_ms) = (6.0f32, 10.0f32, 3.0f32, 2000u64);
    let mut border_keep_both = false;
    let mut border_at_once = 1usize;
    let mut border_holds_at_once = 4usize;
    let mut border_mirror = true;
    let mut raise_priority = true;
    let mut coalesce_acks = true;
    let mut send_as_you_go = true;
    let mut readiness = true;
    let mut felt_first = true;
    let mut client_sockets = true;
    let mut read_slice = 16usize;
    let mut bulk_slice_us = 500u64;
    let mut send_threads = 3usize;
    let mut pack_bulk = true;
    let mut slot_dir: Option<std::path::PathBuf> = None;
    let mut slot_first = 0u16;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => listen = Some(val()?.parse().map_err(|e| format!("--listen: {e}"))?),
            "--backend" => backends.push(val()?.parse::<SocketAddr>().map_err(|e| format!("--backend: {e}"))?),
            "--rule" => rule = Rule::parse(&val()?)?,
            "--idle-s" => idle_s = val()?.parse().map_err(|e| format!("--idle-s: {e}"))?,
            "--report-s" => report_s = val()?.parse().map_err(|e| format!("--report-s: {e}"))?,
            "--seconds" => seconds = val()?.parse().map_err(|e| format!("--seconds: {e}"))?,
            "--max-clients" => max_clients = val()?.parse().map_err(|e| format!("--max-clients: {e}"))?,
            "--in-threads" => in_threads = val()?.parse().map_err(|e| format!("--in-threads: {e}"))?,
            "--control" => {
                let v = val()?;
                if v.parse::<SocketAddr>().is_ok() {
                    return Err(format!("--control {v}: a network port is opt-in now, as --control-udp {v} (decision 34); --control takes a Unix socket path"));
                }
                control = Some(Control::Unix(v.into()));
            }
            "--control-udp" => {
                let a: SocketAddr = val()?.parse().map_err(|e| format!("--control-udp: {e}"))?;
                if !a.ip().is_loopback() {
                    return Err(format!("--control-udp {a}: only a loopback address is allowed"));
                }
                control = Some(Control::Udp(a));
            }
            "--poll-threads" => poll_threads = val()?.parse().map_err(|e| format!("--poll-threads: {e}"))?,
            "--poll-us" => poll_us = Some(val()?.parse().map_err(|e| format!("--poll-us: {e}"))?),
            "--in-poll-us" => in_poll_us = val()?.parse().map_err(|e| format!("--in-poll-us: {e}"))?,
            "--terminate" => terminate = true,
            "--trace" => trace = Some(val()?.into()),
            "--switch-forget-zombies" => forget_zombies = true,
            "--border" => border_x = Some(val()?.parse().map_err(|e| format!("--border: {e}"))?),
            "--region-grid" => region_grid = Some(knox_frontdoor::RegionMap::parse_grid(&val()?)?),
            "--region" => region_rects.push(knox_frontdoor::RegionMap::parse_rect(&val()?)?),
            "--border-start-on" => border_start_on = true,
            "--border-rebalance" => border_rebalance = true,
            "--no-border-defer-vehicle" => border_defer_vehicle = false,
            "--state-file" => state_file = Some(val()?.into()),
            "--max-handshakes-per-ip" => max_handshakes_per_ip = val()?.parse().map_err(|e| format!("--max-handshakes-per-ip: {e}"))?,
            "--border-helper" => border_helper = Some(val()?.parse().map_err(|e| format!("--border-helper: {e}"))?),
            "--border-prepare" => border_prepare = val()?.parse().map_err(|e| format!("--border-prepare: {e}"))?,
            "--border-cancel" => {
                let v = val()?;
                border_cancel = if v == "never" { f32::INFINITY } else { v.parse().map_err(|e| format!("--border-cancel: {e}"))? };
            }
            "--border-hyst" => border_hyst = val()?.parse().map_err(|e| format!("--border-hyst: {e}"))?,
            "--border-dwell-ms" => border_dwell_ms = val()?.parse().map_err(|e| format!("--border-dwell-ms: {e}"))?,
            "--border-keep-both" => border_keep_both = true,
            "--border-holds-at-once" => {
                border_holds_at_once = val()?.parse().map_err(|e| format!("--border-holds-at-once: {e}"))?;
                if border_holds_at_once == 0 {
                    return Err("--border-holds-at-once: at least 1".into());
                }
            }
            "--border-at-once" => {
                border_at_once = val()?.parse().map_err(|e| format!("--border-at-once: {e}"))?;
                if border_at_once == 0 {
                    return Err("--border-at-once: at least 1".into());
                }
            }
            "--border-no-mirror" => border_mirror = false,
            "--no-raise-priority" => raise_priority = false,
            "--no-coalesce-acks" => coalesce_acks = false,
            "--no-send-as-you-go" => send_as_you_go = false,
            "--no-readiness" => readiness = false,
            "--no-felt-first" => felt_first = false,
            "--no-client-sockets" => client_sockets = false,
            "--read-slice" => read_slice = val()?.parse().map_err(|e| format!("--read-slice: {e}"))?,
            "--send-threads" => send_threads = val()?.parse().map_err(|e| format!("--send-threads: {e}"))?,
            "--no-pack-bulk" => pack_bulk = false,
            "--bulk-slice-us" => bulk_slice_us = val()?.parse().map_err(|e| format!("--bulk-slice-us: {e}"))?,
            "--slot-dir" => slot_dir = Some(val()?.into()),
            "--slot-first" => slot_first = val()?.parse().map_err(|e| format!("--slot-first: {e}"))?,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let listen = listen.ok_or("--listen is required")?;
    if backends.is_empty() {
        return Err("at least one --backend is required".into());
    }
    if !(idle_s > 0.0 && report_s > 0.0 && seconds >= 0.0) {
        return Err("--idle-s and --report-s must be > 0, --seconds >= 0".into());
    }
    let mut cfg = Config::new(listen, backends.clone());
    cfg.rule = rule;
    cfg.idle = Duration::from_secs_f64(idle_s);
    cfg.max_clients = max_clients;
    cfg.inbound_threads = in_threads;
    cfg.inbound_poll = (in_poll_us > 0).then(|| Duration::from_micros(in_poll_us));
    if trace.is_some() && !terminate {
        return Err("--trace needs --terminate".into());
    }
    cfg.terminate = terminate;
    if forget_zombies && !terminate {
        return Err("--switch-forget-zombies needs --terminate".into());
    }
    cfg.trace = trace;
    cfg.forget_zombies = forget_zombies;
    if slot_dir.is_some() && !terminate {
        return Err("--slot-dir needs --terminate".into());
    }
    if let Some(d) = &slot_dir {
        std::fs::create_dir_all(d).map_err(|e| format!("--slot-dir {}: {e}", d.display()))?;
    }
    cfg.slot_dir = slot_dir;
    cfg.slot_first = slot_first;
    cfg.raise_priority = raise_priority;
    cfg.coalesce_acks = coalesce_acks;
    cfg.send_as_you_go = send_as_you_go;
    cfg.readiness = readiness;
    if read_slice == 0 || bulk_slice_us == 0 {
        return Err("--read-slice and --bulk-slice-us must be at least 1".into());
    }
    cfg.felt_first = felt_first;
    cfg.client_sockets = client_sockets;
    cfg.read_slice = read_slice;
    cfg.bulk_slice = std::time::Duration::from_micros(bulk_slice_us);
    cfg.send_threads = send_threads;
    cfg.pack_bulk = pack_bulk;
    cfg.state_file = state_file;
    cfg.max_handshakes_per_ip = max_handshakes_per_ip;
    let custom_regions = if let Some(rm) = region_grid {
        Some(rm)
    } else if !region_rects.is_empty() {
        Some(knox_frontdoor::RegionMap { rects: region_rects })
    } else {
        None
    };
    if border_x.is_some() || custom_regions.is_some() {
        if !terminate {
            return Err("--border / --region-grid / --region needs --terminate".into());
        }
        if let Some(ref rm) = custom_regions {
            if rm.rects.len() < 2 {
                return Err("multi-region layout needs at least 2 regions".into());
            }
            for r in &rm.rects {
                if r.backend >= cfg.backends.len() {
                    return Err(format!("region references backend {} but only {} backends were given", r.backend, cfg.backends.len()));
                }
            }
        } else if cfg.backends.len() != 2 {
            return Err("--border needs exactly two backends (0 west of the line, 1 east); use --region-grid or --region for N backends".into());
        }
        let helper = border_helper.ok_or("--border / --region-grid / --region needs --border-helper")?;
        cfg.border = Some(knox_frontdoor::Border {
            x: border_x.unwrap_or(0.0),
            prepare: border_prepare,
            cancel: border_cancel,
            hyst: border_hyst,
            dwell_ms: border_dwell_ms,
            at_once: border_at_once,
            holds_at_once: border_holds_at_once,
            helper,
            keep_both: border_keep_both,
            mirror: border_mirror,
            regions: custom_regions,
            defer_vehicle: border_defer_vehicle,
            start_on: border_start_on,
            rebalance: border_rebalance,
        });
    }
    cfg.control = control.clone();
    cfg.poll_threads = poll_threads;
    // With --terminate the door reads the server sockets in its one loop, which waits up to a
    // period for a client datagram first: at 1000 us a server datagram could wait 2 ms at p99,
    // at 250 us 1.3 ms, for 60% more of the door's CPU (docs/FRONTDOOR.md, 2026-11-30).
    let poll_us = poll_us.unwrap_or(if terminate { 250 } else { 1000 });
    cfg.poll_period = Duration::from_micros(poll_us.max(1));
    let door = Door::start(cfg).map_err(|e| format!("cannot start on {listen}: {e}"))?;
    let bound = door.local_addr().map_err(|e| e.to_string())?;
    let list: Vec<String> = backends.iter().map(|b| b.to_string()).collect();
    println!(
        "KNOX FRONTDOOR | listening on {bound} | backends {} | rule {rule:?} | idle {idle_s} s | max clients {max_clients} | inbound threads {in_threads} {} | {}way back: {} | control {} | pid {}",
        list.join(", "),
        if in_poll_us > 0 { format!("(drained every {in_poll_us} us)") } else { "(blocking)".to_string() },
        if terminate { "RakNet ended at the door (terminate) | " } else { "" },
        if poll_threads == 0 { "a thread per upstream socket".to_string() } else { format!("{poll_threads} polling threads every {poll_us} us") },
        control.as_ref().map(|c| c.to_string()).unwrap_or_else(|| "off".into()),
        std::process::id()
    );
    let start = Instant::now();
    let period = Duration::from_secs_f64(report_s);
    let mut next = period;
    loop {
        let el = start.elapsed();
        if seconds > 0.0 && el.as_secs_f64() >= seconds {
            break;
        }
        if el >= next {
            println!("{}", door.snapshot().line());
            next += period;
        }
        thread::sleep(Duration::from_millis(100));
    }
    println!("{} | final", door.snapshot().line());
    door.stop();
    Ok(())
}
