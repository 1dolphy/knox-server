//! `knox-panel`: Zero-dependency, `#![forbid(unsafe_code)]` Mission-Control Web Dashboard,
//! Prometheus `/metrics` exporter, interactive Kentucky map backend, console bridge, hot backup
//! trigger, and Discord webhook alert daemon for Knox Server (single-node or multi-region cluster).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PANEL_HTML: &str = include_str!("../panel_ui.html");
const MAX_REQ_BYTES: usize = 65_536;

#[derive(Clone, Debug)]
struct NodeSpec {
    name: String,
    live_json: PathBuf,
    server_log: PathBuf,
    ferric_log: PathBuf,
    console_fifo: PathBuf,
}

#[derive(Clone, Debug)]
struct PanelConfig {
    bind: String,
    server_name: String,
    mode: String,
    max_players: u32,
    split_x: Option<i32>,
    grid_xs: Vec<i32>,
    grid_ys: Vec<i32>,
    nodes: Vec<NodeSpec>,
    door_sock: Option<PathBuf>,
    backup_dir: Option<PathBuf>,
    backup_script: Option<PathBuf>,
    token: String,
    discord_webhook: Option<String>,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn const_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Extracts a numeric JSON field (`"key":123.45`) from a flat/nested JSON string without external deps.
fn json_num(raw: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\":");
    let pos = raw.find(&needle)? + needle.len();
    let rest = raw[pos..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

/// Extracts a simple unescaped JSON string field (`"key":"val"`).
fn json_str(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = raw.find(&needle)? + needle.len();
    let rest = raw[pos..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn tail_lines(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let slice = if bytes.len() > 65_536 {
        &bytes[bytes.len() - 65_536..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if lines.len() > max_lines {
        lines.drain(0..lines.len() - max_lines);
    }
    lines
}

#[derive(Clone, Debug, Default)]
struct FerricAudit {
    patches: u32,
    errors: u32,
    tail: Vec<String>,
}

fn audit_ferric_log(path: &Path) -> FerricAudit {
    let Ok(text) = fs::read_to_string(path) else {
        return FerricAudit::default();
    };
    let mut patches = 0u32;
    let mut errors = 0u32;
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.contains(": patched ") || line.contains("wrapped ") {
            patches += 1;
        }
        let low = line.to_ascii_lowercase();
        if low.contains("refused")
            || low.contains("failed")
            || low.contains("mismatch")
            || low.contains("exception")
            || low.contains(" error")
        {
            errors += 1;
        }
        lines.push(line.to_string());
    }
    if lines.len() > 40 {
        lines.drain(0..lines.len() - 40);
    }
    FerricAudit {
        patches,
        errors,
        tail: lines,
    }
}

fn query_frontdoor(sock_path: &Path, cmd: &str) -> Option<String> {
    let mut s = UnixStream::connect(sock_path).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(800)));
    s.write_all(cmd.as_bytes()).ok()?;
    s.write_all(b"\n").ok()?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    Some(String::from_utf8_lossy(&buf).trim().to_string())
}

struct BackupInfo {
    name: String,
    bytes: u64,
    mtime_ms: u64,
}

fn list_backups(dir: &Path) -> Vec<BackupInfo> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if !name.ends_with(".tar.gz") {
            continue;
        }
        if let Ok(meta) = ent.metadata() {
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            out.push(BackupInfo {
                name,
                bytes: meta.len(),
                mtime_ms,
            });
        }
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.mtime_ms));
    out.truncate(30);
    out
}

fn build_state_json(cfg: &PanelConfig) -> String {
    let now = now_unix_ms();
    let mut out = String::with_capacity(8192);
    out.push_str("{\"server_name\":");
    push_json_str(&mut out, &cfg.server_name);
    out.push_str(",\"mode\":");
    push_json_str(&mut out, &cfg.mode);
    let _ = write!(out, ",\"unix_ms\":{},\"max_players\":{}", now, cfg.max_players);
    if let Some(sx) = cfg.split_x {
        let _ = write!(out, ",\"split_x\":{sx}");
    } else {
        out.push_str(",\"split_x\":null");
    }
    out.push_str(",\"grid_xs\":[");
    for (i, x) in cfg.grid_xs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{x}");
    }
    out.push_str("],\"grid_ys\":[");
    for (i, y) in cfg.grid_ys.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{y}");
    }
    out.push_str("],\"frontdoor_stats\":");
    if let Some(sock) = cfg.door_sock.as_deref()
        && let Some(stats) = query_frontdoor(sock, "stats")
    {
        push_json_str(&mut out, &stats);
    } else {
        out.push_str("null");
    }

    out.push_str(",\"nodes\":[");
    for (idx, n) in cfg.nodes.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let raw_live = fs::read_to_string(&n.live_json)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.starts_with('{') && s.ends_with('}'));
        let stale = match &raw_live {
            Some(raw) => json_num(raw, "unix_ms")
                .map(|t| now.saturating_sub(t as u64) > 10_000)
                .unwrap_or(true),
            None => true,
        };
        let audit = audit_ferric_log(&n.ferric_log);
        let log_tail = tail_lines(&n.server_log, 60);

        out.push_str("{\"name\":");
        push_json_str(&mut out, &n.name);
        let _ = write!(
            out,
            ",\"stale\":{},\"ferric_patches\":{},\"ferric_errors\":{},\"telemetry\":",
            stale, audit.patches, audit.errors
        );
        if let Some(raw) = &raw_live {
            out.push_str(raw);
        } else {
            out.push_str("null");
        }
        out.push_str(",\"log_tail\":[");
        for (i, l) in log_tail.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, l);
        }
        out.push_str("],\"ferric_tail\":[");
        for (i, l) in audit.tail.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, l);
        }
        out.push_str("]}");
    }

    out.push_str("],\"backups\":[");
    if let Some(bdir) = cfg.backup_dir.as_deref() {
        for (i, b) in list_backups(bdir).iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            push_json_str(&mut out, &b.name);
            let _ = write!(out, ",\"bytes\":{},\"mtime_ms\":{}}}", b.bytes, b.mtime_ms);
        }
    }
    out.push_str("]}\n");
    out
}

fn build_prometheus_metrics(cfg: &PanelConfig) -> String {
    let now = now_unix_ms();
    let mut out = String::with_capacity(4096);
    out.push_str("# HELP knox_node_up 1 if the node emitted live telemetry within the last 10s.\n");
    out.push_str("# TYPE knox_node_up gauge\n");
    out.push_str("# HELP knox_tps Actual ticks per second.\n");
    out.push_str("# TYPE knox_tps gauge\n");
    out.push_str("# HELP knox_tick_p50_ms Median tick duration in milliseconds.\n");
    out.push_str("# TYPE knox_tick_p50_ms gauge\n");
    out.push_str("# HELP knox_tick_p99_ms 99th percentile tick duration in milliseconds.\n");
    out.push_str("# TYPE knox_tick_p99_ms gauge\n");
    out.push_str("# HELP knox_tick_max_ms Max tick duration in rolling 60s window.\n");
    out.push_str("# TYPE knox_tick_max_ms gauge\n");
    out.push_str("# HELP knox_late_ticks_total Total late ticks since server start.\n");
    out.push_str("# TYPE knox_late_ticks_total counter\n");
    out.push_str("# HELP knox_players_online Currently connected players on the node.\n");
    out.push_str("# TYPE knox_players_online gauge\n");
    out.push_str("# HELP knox_chunk_cache_hits_total Same-tick chunk serialization cache hits.\n");
    out.push_str("# TYPE knox_chunk_cache_hits_total counter\n");
    out.push_str("# HELP knox_chunk_cache_bytes_saved_total Duplicate serialized chunk bytes avoided.\n");
    out.push_str("# TYPE knox_chunk_cache_bytes_saved_total counter\n");
    out.push_str("# HELP knox_admission_waiting Players currently waiting in adaptive login queue.\n");
    out.push_str("# TYPE knox_admission_waiting gauge\n");
    out.push_str("# HELP knox_id_guard_collisions_prevented_total 16-bit network ID collisions prevented.\n");
    out.push_str("# TYPE knox_id_guard_collisions_prevented_total counter\n");
    out.push_str("# HELP knox_ferric_patches_active Active ferric bytecode patches verified in ferric.log.\n");
    out.push_str("# TYPE knox_ferric_patches_active gauge\n");
    out.push_str("# HELP knox_ferric_patch_errors Refusals or errors found in ferric.log.\n");
    out.push_str("# TYPE knox_ferric_patch_errors gauge\n");
    out.push_str("# HELP knox_world_horde_zombies Total strategic map-wide migrating zombies tracked across Kentucky.\n");
    out.push_str("# TYPE knox_world_horde_zombies gauge\n");
    out.push_str("# HELP knox_world_horde_materialized_total Migrating horde zombies materialized into PZ 42.22.2.\n");
    out.push_str("# TYPE knox_world_horde_materialized_total counter\n");
    out.push_str("# HELP knox_fast_save_parallel_total Parallel work-stealing ServerMap.SaveAll runs.\n");
    out.push_str("# TYPE knox_fast_save_parallel_total counter\n");
    out.push_str("# HELP knox_parallel_packer_arena_hits_total Pre-encoded ZombiePacket Wire Arena memcpy emissions.\n");
    out.push_str("# TYPE knox_parallel_packer_arena_hits_total counter\n");
    out.push_str("# HELP knox_parallel_packer_arena_saved_kb Duplicate ZombiePacket bytes avoided via Wire Arena (KiB).\n");
    out.push_str("# TYPE knox_parallel_packer_arena_saved_kb counter\n");
    out.push_str("# HELP knox_fast_zombie_ingest_flag_calls_total Zero-alloc setBooleanVariables calls processed.\n");
    out.push_str("# TYPE knox_fast_zombie_ingest_flag_calls_total counter\n");

    for n in &cfg.nodes {
        let lbl = n.name.replace('"', "");
        let audit = audit_ferric_log(&n.ferric_log);
        let _ = writeln!(out, "knox_ferric_patches_active{{node=\"{lbl}\"}} {}", audit.patches);
        let _ = writeln!(out, "knox_ferric_patch_errors{{node=\"{lbl}\"}} {}", audit.errors);

        let raw = fs::read_to_string(&n.live_json).ok();
        let up = raw
            .as_deref()
            .and_then(|r| json_num(r, "unix_ms"))
            .is_some_and(|t| now.saturating_sub(t as u64) <= 10_000);
        let _ = writeln!(out, "knox_node_up{{node=\"{lbl}\"}} {}", u8::from(up));
        if let Some(r) = raw.as_deref() {
            let g = |k: &str| json_num(r, k).unwrap_or(0.0);
            let _ = writeln!(out, "knox_tps{{node=\"{lbl}\"}} {:.2}", g("actual_tps"));
            let _ = writeln!(out, "knox_tick_p50_ms{{node=\"{lbl}\"}} {:.2}", g("tick_p50_ms"));
            let _ = writeln!(out, "knox_tick_p99_ms{{node=\"{lbl}\"}} {:.2}", g("tick_p99_ms"));
            let _ = writeln!(out, "knox_tick_max_ms{{node=\"{lbl}\"}} {:.2}", g("tick_max_ms"));
            let _ = writeln!(out, "knox_late_ticks_total{{node=\"{lbl}\"}} {:.0}", g("late_ticks_total"));
            let _ = writeln!(out, "knox_players_online{{node=\"{lbl}\"}} {:.0}", g("player_count"));
            let _ = writeln!(out, "knox_chunk_cache_hits_total{{node=\"{lbl}\"}} {:.0}", g("chunk_cache_hits"));
            let _ = writeln!(
                out,
                "knox_chunk_cache_bytes_saved_total{{node=\"{lbl}\"}} {:.0}",
                g("chunk_cache_bytes_saved")
            );
            let _ = writeln!(out, "knox_admission_waiting{{node=\"{lbl}\"}} {:.0}", g("admission_waiting"));
            let _ = writeln!(
                out,
                "knox_id_guard_collisions_prevented_total{{node=\"{lbl}\"}} {:.0}",
                g("id_guard_collisions_prevented")
            );
            let _ = writeln!(out, "knox_world_horde_zombies{{node=\"{lbl}\"}} {:.0}", g("zombies_total"));
            let _ = writeln!(
                out,
                "knox_world_horde_materialized_total{{node=\"{lbl}\"}} {:.0}",
                g("materialized_total")
            );
            let _ = writeln!(
                out,
                "knox_fast_save_parallel_total{{node=\"{lbl}\"}} {:.0}",
                g("fast_save_parallel")
            );
            let _ = writeln!(
                out,
                "knox_parallel_packer_arena_hits_total{{node=\"{lbl}\"}} {:.0}",
                g("parallel_packer_arena_hits")
            );
            let _ = writeln!(
                out,
                "knox_parallel_packer_arena_saved_kb{{node=\"{lbl}\"}} {:.0}",
                g("parallel_packer_arena_saved_kb")
            );
            let _ = writeln!(
                out,
                "knox_fast_zombie_ingest_flag_calls_total{{node=\"{lbl}\"}} {:.0}",
                g("fast_zombie_ingest_flag_calls")
            );
        }
    }
    out
}

fn send_discord_alert(webhook: &str, title: &str, desc: &str, color: u32) {
    let mut payload = String::with_capacity(512);
    payload.push_str("{\"username\":\"Knox Server\",\"embeds\":[{\"title\":");
    push_json_str(&mut payload, title);
    payload.push_str(",\"description\":");
    push_json_str(&mut payload, desc);
    let _ = write!(payload, ",\"color\":{color}}}]}}");
    let _ = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "5",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-d",
            &payload,
            webhook,
        ])
        .output();
}

fn spawn_alert_monitor(cfg: Arc<PanelConfig>) {
    let Some(webhook) = cfg.discord_webhook.clone() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("knox-alerts".into())
        .spawn(move || {
            let mut last_sent: HashMap<String, Instant> = HashMap::new();
            let cooldown = Duration::from_secs(300);
            loop {
                std::thread::sleep(Duration::from_secs(15));
                let now = now_unix_ms();
                for n in &cfg.nodes {
                    let Ok(raw) = fs::read_to_string(&n.live_json) else {
                        continue;
                    };
                    let ts = json_num(&raw, "unix_ms").unwrap_or(0.0) as u64;
                    let stale = now.saturating_sub(ts) > 20_000;
                    let tps = json_num(&raw, "actual_tps").unwrap_or(0.0);
                    let hz = json_num(&raw, "target_hz").unwrap_or(10.0).max(1.0);
                    let p99 = json_num(&raw, "tick_p99_ms").unwrap_or(0.0);
                    let players = json_num(&raw, "player_count").unwrap_or(0.0) as u32;

                    let (key, msg, col) = if stale {
                        (
                            format!("stale:{}", n.name),
                            format!("Node `{}` stopped reporting telemetry (>20s stale).", n.name),
                            0xEF4444u32,
                        )
                    } else if tps > 0.1 && tps < hz * 0.70 {
                        (
                            format!("tps:{}", n.name),
                            format!(
                                "Node `{}` TPS degraded: **{tps:.1} / {hz:.0} Hz** (p99 {p99:.1} ms, {players} players).",
                                n.name
                            ),
                            0xF59E0Bu32,
                        )
                    } else {
                        continue;
                    };
                    let due = last_sent
                        .get(&key)
                        .is_none_or(|t| t.elapsed() >= cooldown);
                    if due {
                        last_sent.insert(key, Instant::now());
                        send_discord_alert(&webhook, &format!("Knox Alert — {}", cfg.server_name), &msg, col);
                    }
                }
            }
        });
}

fn write_http(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_client(mut stream: TcpStream, cfg: &PanelConfig) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        write_http(&mut stream, "400 Bad Request", "text/plain", b"bad request");
        return;
    }
    let method = parts[0];
    let full_target = parts[1];
    let (path, query) = full_target.split_once('?').unwrap_or((full_target, ""));

    let mut content_len = 0usize;
    let mut hdr_token = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(MAX_REQ_BYTES);
            } else if k.eq_ignore_ascii_case("x-knox-token") {
                hdr_token = v.trim().to_string();
            }
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        write_http(&mut stream, "400 Bad Request", "text/plain", b"incomplete body");
        return;
    }
    let body_str = String::from_utf8_lossy(&body);

    let query_token = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .unwrap_or("");
    let supplied_tok = if !hdr_token.is_empty() {
        hdr_token.as_str()
    } else {
        query_token
    };
    let authed = cfg.token.is_empty() || const_time_eq(supplied_tok.as_bytes(), cfg.token.as_bytes());

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http(&mut stream, "200 OK", "text/html; charset=utf-8", PANEL_HTML.as_bytes());
        }
        ("GET", "/healthz") => {
            write_http(&mut stream, "200 OK", "application/json", b"{\"ok\":true}\n");
        }
        ("GET", "/api/state") => {
            let json = build_state_json(cfg);
            write_http(&mut stream, "200 OK", "application/json", json.as_bytes());
        }
        ("GET", "/metrics") => {
            let prom = build_prometheus_metrics(cfg);
            write_http(
                &mut stream,
                "200 OK",
                "text/plain; version=0.0.4; charset=utf-8",
                prom.as_bytes(),
            );
        }
        ("POST", "/api/console") => {
            if !authed {
                write_http(&mut stream, "401 Unauthorized", "text/plain", b"unauthorized");
                return;
            }
            let Some(cmd) = json_str(&body_str, "command") else {
                write_http(&mut stream, "400 Bad Request", "text/plain", b"missing command");
                return;
            };
            if cmd.is_empty() || cmd.len() > 256 || cmd.chars().any(|c| c == '\n' || c == '\r' || (c as u32) < 0x20) {
                write_http(&mut stream, "400 Bad Request", "text/plain", b"invalid command");
                return;
            }
            let target_node = json_str(&body_str, "node").unwrap_or_else(|| {
                cfg.nodes.first().map_or_else(|| "primary".into(), |n| n.name.clone())
            });
            let Some(node) = cfg.nodes.iter().find(|n| n.name == target_node) else {
                write_http(&mut stream, "404 Not Found", "text/plain", b"unknown node");
                return;
            };
            match OpenOptions::new().write(true).open(&node.console_fifo) {
                Ok(mut f) => {
                    if writeln!(f, "{cmd}").is_ok() {
                        write_http(&mut stream, "200 OK", "application/json", b"{\"ok\":true}\n");
                    } else {
                        write_http(&mut stream, "500 Internal Server Error", "text/plain", b"fifo write failed");
                    }
                }
                Err(e) => {
                    let msg = format!("console unavailable ({}): {e}", node.console_fifo.display());
                    write_http(&mut stream, "503 Service Unavailable", "text/plain", msg.as_bytes());
                }
            }
        }
        ("POST", "/api/backup") => {
            if !authed {
                write_http(&mut stream, "401 Unauthorized", "text/plain", b"unauthorized");
                return;
            }
            let Some(script) = cfg.backup_script.as_deref() else {
                write_http(&mut stream, "501 Not Implemented", "text/plain", b"backup script not configured");
                return;
            };
            match Command::new(script).args(["backup", "create"]).output() {
                Ok(out) if out.status.success() => {
                    let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if let Some(wh) = cfg.discord_webhook.as_deref() {
                        send_discord_alert(wh, &format!("Hot Backup — {}", cfg.server_name), &msg, 0x10B981);
                    }
                    write_http(&mut stream, "200 OK", "text/plain", msg.as_bytes());
                }
                Ok(out) => {
                    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    write_http(&mut stream, "500 Internal Server Error", "text/plain", msg.as_bytes());
                }
                Err(e) => {
                    let msg = format!("backup failed: {e}");
                    write_http(&mut stream, "500 Internal Server Error", "text/plain", msg.as_bytes());
                }
            }
        }
        ("POST", "/api/cluster/ctl") => {
            if !authed {
                write_http(&mut stream, "401 Unauthorized", "text/plain", b"unauthorized");
                return;
            }
            let Some(sock) = cfg.door_sock.as_deref() else {
                write_http(&mut stream, "501 Not Implemented", "text/plain", b"cluster control not configured");
                return;
            };
            let Some(cmd) = json_str(&body_str, "command") else {
                write_http(&mut stream, "400 Bad Request", "text/plain", b"missing command");
                return;
            };
            let allowed = cmd == "stats"
                || cmd == "players"
                || cmd == "border-status"
                || cmd.starts_with("set-border ")
                || cmd.starts_with("where ")
                || cmd.starts_with("set-backend ");
            if !allowed || cmd.contains('\n') || cmd.contains('\r') || cmd.len() > 128 {
                write_http(&mut stream, "400 Bad Request", "text/plain", b"command not allowed");
                return;
            }
            match query_frontdoor(sock, &cmd) {
                Some(reply) => write_http(&mut stream, "200 OK", "text/plain", reply.as_bytes()),
                None => write_http(&mut stream, "503 Service Unavailable", "text/plain", b"frontdoor unreachable"),
            }
        }
        _ => write_http(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

fn parse_node_spec(raw: &str) -> Result<NodeSpec, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 5 {
        return Err(format!(
            "invalid --node '{raw}', expected name:live.json:server.log:ferric.log:console_fifo"
        ));
    }
    Ok(NodeSpec {
        name: parts[0].to_string(),
        live_json: PathBuf::from(parts[1]),
        server_log: PathBuf::from(parts[2]),
        ferric_log: PathBuf::from(parts[3]),
        console_fifo: PathBuf::from(parts[4]),
    })
}

fn parse_grid(raw: &str) -> (Vec<i32>, Vec<i32>) {
    let (xs_s, ys_s) = raw.split_once(';').unwrap_or((raw, ""));
    let parse_list = |s: &str| -> Vec<i32> {
        s.split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .collect()
    };
    (parse_list(xs_s), parse_list(ys_s))
}

fn parse_args() -> Result<PanelConfig, String> {
    let mut cfg = PanelConfig {
        bind: "127.0.0.1:27480".into(),
        server_name: "Knox Server".into(),
        mode: "single".into(),
        max_players: 500,
        split_x: None,
        grid_xs: Vec::new(),
        grid_ys: Vec::new(),
        nodes: Vec::new(),
        door_sock: None,
        backup_dir: None,
        backup_script: None,
        token: String::new(),
        discord_webhook: None,
    };

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut next = || it.next().ok_or_else(|| format!("missing value for {arg}"));
        match arg.as_str() {
            "--bind" => cfg.bind = next()?,
            "--server-name" => cfg.server_name = next()?,
            "--mode" => cfg.mode = next()?,
            "--max-players" => cfg.max_players = next()?.parse().map_err(|_| "bad --max-players")?,
            "--split-x" => cfg.split_x = Some(next()?.parse().map_err(|_| "bad --split-x")?),
            "--grid" => {
                let (xs, ys) = parse_grid(&next()?);
                cfg.grid_xs = xs;
                cfg.grid_ys = ys;
            }
            "--node" => cfg.nodes.push(parse_node_spec(&next()?)?),
            "--door-sock" => cfg.door_sock = Some(PathBuf::from(next()?)),
            "--backup-dir" => cfg.backup_dir = Some(PathBuf::from(next()?)),
            "--backup-script" => cfg.backup_script = Some(PathBuf::from(next()?)),
            "--token" => cfg.token = next()?,
            "--discord-webhook" => {
                let wh = next()?;
                if !wh.is_empty() {
                    cfg.discord_webhook = Some(wh);
                }
            }
            "--help" | "-h" => {
                println!(
                    "knox-panel --bind 127.0.0.1:27480 --mode single|cluster --node name:live.json:server.log:ferric.log:console [--door-sock PATH] [--backup-dir DIR] [--backup-script PATH] [--token SECRET] [--discord-webhook URL]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn serve_listener(listener: TcpListener, cfg: Arc<PanelConfig>) {
    for conn in listener.incoming().flatten() {
        let c = Arc::clone(&cfg);
        let _ = std::thread::Builder::new()
            .name("knox-http".into())
            .spawn(move || handle_client(conn, &c));
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("knox-panel: {e}");
            std::process::exit(2);
        }
    };
    let listener = match TcpListener::bind(&cfg.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("knox-panel: bind {} failed: {e}", cfg.bind);
            std::process::exit(1);
        }
    };
    let local: SocketAddr = listener.local_addr().expect("local_addr");
    println!(
        "knox-panel: Mission Control listening on http://{local} (mode={}, nodes={})",
        cfg.mode,
        cfg.nodes.len()
    );
    spawn_alert_monitor(Arc::clone(&cfg));
    serve_listener(listener, cfg);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_req(addr: SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    #[test]
    fn panel_serves_ui_state_prometheus_and_enforces_console_auth() {
        let dir = std::env::temp_dir().join(format!("knox-panel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let live = dir.join("live.json");
        let slog = dir.join("server.log");
        let flog = dir.join("ferric.log");
        let console = dir.join("console.txt");
        fs::write(
            &live,
            format!(
                "{{\"node\":\"primary\",\"unix_ms\":{},\"uptime_s\":42,\"target_hz\":10,\"actual_tps\":10.0,\
                 \"tick_p50_ms\":12.4,\"tick_p95_ms\":18.2,\"tick_p99_ms\":22.5,\"tick_max_ms\":25.0,\
                 \"late_ticks_total\":0,\"player_count\":1,\"patches\":{{\"chunk_cache_hits\":99,\
                 \"chunk_cache_bytes_saved\":1048576,\"admission_waiting\":0,\"id_guard_collisions_prevented\":3}},\
                 \"players\":[{{\"id\":1,\"name\":\"Alice\",\"x\":10650.0,\"y\":9900.0,\"z\":0}}]}}",
                now_unix_ms()
            ),
        )
        .unwrap();
        fs::write(&slog, "LOG: *** SERVER STARTED ****\n").unwrap();
        fs::write(
            &flog,
            "[ferric] INFO libknox_ferric.dylib: patched zombie/network/GameServer.startServer()V\n\
             [ferric] INFO wrapped 3 method(s) of zombie/network/ServerMap\n",
        )
        .unwrap();
        fs::write(&console, "").unwrap();

        let cfg = Arc::new(PanelConfig {
            bind: "127.0.0.1:0".into(),
            server_name: "Knox Test".into(),
            mode: "single".into(),
            max_players: 500,
            split_x: None,
            grid_xs: Vec::new(),
            grid_ys: Vec::new(),
            nodes: vec![NodeSpec {
                name: "primary".into(),
                live_json: live,
                server_log: slog,
                ferric_log: flog,
                console_fifo: console.clone(),
            }],
            door_sock: None,
            backup_dir: None,
            backup_script: None,
            token: "secret123".into(),
            discord_webhook: None,
        });

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg_bg = Arc::clone(&cfg);
        std::thread::spawn(move || {
            for conn in listener.incoming().take(6).flatten() {
                handle_client(conn, &cfg_bg);
            }
        });

        // 1. UI HTML
        let r_ui = http_req(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(r_ui.starts_with("HTTP/1.1 200 OK"));
        assert!(r_ui.contains("Knox Server — Mission Control"));

        // 2. JSON state API
        let r_api = http_req(addr, "GET /api/state HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(r_api.starts_with("HTTP/1.1 200 OK"));
        assert!(r_api.contains("\"ferric_patches\":2"));
        assert!(r_api.contains("\"ferric_errors\":0"));
        assert!(r_api.contains("\"Alice\""));

        // 3. Prometheus metrics
        let r_prom = http_req(addr, "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(r_prom.starts_with("HTTP/1.1 200 OK"));
        assert!(r_prom.contains("knox_node_up{node=\"primary\"} 1"));
        assert!(r_prom.contains("knox_chunk_cache_hits_total{node=\"primary\"} 99"));
        assert!(r_prom.contains("knox_id_guard_collisions_prevented_total{node=\"primary\"} 3"));

        // 4. Negative control: POST /api/console without token MUST return 401
        let body = "{\"node\":\"primary\",\"command\":\"players\"}";
        let r_unauth = http_req(
            addr,
            &format!(
                "POST /api/console HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(r_unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        // 5. Authorized POST /api/console writes command cleanly
        let r_ok = http_req(
            addr,
            &format!(
                "POST /api/console HTTP/1.1\r\nHost: localhost\r\nX-Knox-Token: secret123\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(r_ok.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(fs::read_to_string(&console).unwrap().trim(), "players");

        let _ = fs::remove_dir_all(&dir);
    }
}
