//! `knox-runmap`: a top-down picture of a Knox-zombie run, for debugging (the owner's standing
//! ask: "Make visualizations for debugging for yourself too").
//!
//!   knox-runmap <map dir> <tile_definitions dir> <knox_zombies.log>
//!               [--client <knox_client log>] [--ferric <ferric.log>] [--player X,Y] [--out <file.svg>]
//!
//! North up, one floor (the one most positions are on). Drawn from the files, nothing else:
//! - the real map as Knox holds it (`load_map_window`): walls light grey, doors brown, windows
//!   blue, indoor floor darker, tiles nobody can stand on darkest;
//! - each Knox zombie's track from the server's log (one colour per zombie; hollow ring at its
//!   first position, filled dot and its id at its last);
//! - with `--client`: where the client showed Knox's zombies (white dots, every 5th; they should
//!   sit on the tracks), the player's track (`me` lines; green), and every door or window edge
//!   the client logged: thumped (orange square), crossed while it read passable (green ring),
//!   crossed while it read closed (red cross);
//! - with `--ferric`: each breach the server logged (ring on the edge: green when the game's
//!   window or door was broken too, red when it was not), labelled with its outcome and time;
//! - `--player X,Y` marks a player position for logs without `me` lines.
//!
//! Writes an SVG (default: beside the server log, `runmap.svg`) and, where macOS's `qlmanage` is
//! there, a PNG beside it.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use knox_world::formats::{TileCatalog, load_map_window};
use knox_world::{
    ChunkStore, TILE_DOOR_N, TILE_DOOR_W, TILE_INDOOR, TILE_WALL_N, TILE_WALL_W, TILE_WIN_N, TILE_WIN_W, tile_walkable,
};

const PALETTE: [&str; 8] = ["#ff5a4f", "#ffd24a", "#c39bff", "#ff9f40", "#ff66d9", "#4fd1ff", "#a3e635", "#f472b6"];

struct Edge {
    x: i32,
    y: i32,
    north: bool,
    tag: String,
    label: String,
}

struct Breach {
    what: String,
    x: i32,
    y: i32,
    north: bool,
    ms: u64,
    outcome: String,
}

fn clock(ms: u64) -> String {
    let s = (ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, (s / 60) % 60, s % 60)
}

fn parse_breach(line: &str) -> Option<Breach> {
    let rest = &line[line.find("breach ")? + 7..];
    let t: Vec<&str> = rest.split_whitespace().collect();
    // window W at 10720,10630,0 unix_ms 1795965606965: smashed (...)
    if t.len() < 7 || t[2] != "at" || t[4] != "unix_ms" {
        return None;
    }
    let xyz: Vec<i32> = t[3].split(',').filter_map(|v| v.parse().ok()).collect();
    if xyz.len() != 3 {
        return None;
    }
    Some(Breach {
        what: t[0].to_string(),
        x: xyz[0],
        y: xyz[1],
        north: t[1] == "N",
        ms: t[5].trim_end_matches(':').parse().ok()?,
        outcome: t[6].to_string(),
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!(
            "usage: knox-runmap <map dir> <tile_definitions dir> <knox_zombies.log> [--client <log>] [--ferric <log>] [--player X,Y] [--out <svg>]"
        );
        std::process::exit(2);
    }
    let (mut client, mut ferric, mut player, mut out) = (None, None, None, None);
    let mut i = 4;
    while i + 1 < args.len() {
        match args[i].as_str() {
            "--client" => client = Some(args[i + 1].clone()),
            "--ferric" => ferric = Some(args[i + 1].clone()),
            "--player" => {
                let v: Vec<f32> = args[i + 1].split(',').filter_map(|s| s.parse().ok()).collect();
                if v.len() == 2 {
                    player = Some((v[0], v[1]));
                }
            }
            "--out" => out = Some(PathBuf::from(&args[i + 1])),
            other => {
                eprintln!("unknown option {other}");
                std::process::exit(2);
            }
        }
        i += 2;
    }

    // Server: id -> [(seq, x, y, z)].
    let text = std::fs::read_to_string(&args[3]).unwrap_or_else(|e| panic!("{}: {e}", args[3]));
    let mut tracks: BTreeMap<u32, Vec<(u32, f32, f32, i32)>> = BTreeMap::new();
    let mut floors: HashMap<i32, u64> = HashMap::new();
    for line in text.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() != 7 {
            continue;
        }
        if let (Ok(seq), Ok(id), Ok(x), Ok(y), Ok(z)) = (p[0].parse::<u32>(), p[2].parse::<u32>(), p[3].parse::<f32>(), p[4].parse::<f32>(), p[5].parse::<i32>()) {
            tracks.entry(id).or_default().push((seq, x, y, z));
            *floors.entry(z).or_default() += 1;
        }
    }
    if tracks.is_empty() {
        eprintln!("no positions in {}", args[3]);
        std::process::exit(2);
    }
    let floor = floors.iter().max_by_key(|(_, n)| **n).map_or(0, |(z, _)| *z);

    // Client: shown zombies, the player, edges.
    let (mut shown, mut me, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    if let Some(c) = &client {
        let t = std::fs::read_to_string(c).unwrap_or_else(|e| panic!("{c}: {e}"));
        let mut n_obs = 0u64;
        for line in t.lines() {
            let p: Vec<&str> = line.split_whitespace().collect();
            match p.first().copied() {
                Some("obs") if p.len() == 8 && p[7] == "1" => {
                    n_obs += 1;
                    if n_obs % 5 == 0
                        && let (Ok(x), Ok(y)) = (p[4].parse::<f32>(), p[5].parse::<f32>())
                    {
                        shown.push((x, y));
                    }
                }
                Some("me") if p.len() == 6 => {
                    if let (Ok(x), Ok(y)) = (p[3].parse::<f32>(), p[4].parse::<f32>()) {
                        me.push((x, y));
                    }
                }
                Some("edge") if p.len() == 11 => {
                    if let (Ok(x), Ok(y)) = (p[4].parse::<i32>(), p[5].parse::<i32>()) {
                        edges.push(Edge { x, y, north: p[7] == "N", tag: p[8].to_string(), label: format!("{} {}", p[9], p[10]) });
                    }
                }
                _ => {}
            }
        }
    }
    let breaches: Vec<Breach> = match &ferric {
        Some(f) => std::fs::read_to_string(f).unwrap_or_else(|e| panic!("{f}: {e}")).lines().filter_map(parse_breach).collect(),
        None => Vec::new(),
    };

    // Bounds over everything drawn, plus a margin.
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut grow = |x: f32, y: f32| {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    };
    for t in tracks.values() {
        for &(_, x, y, _) in t {
            grow(x, y);
        }
    }
    for &(x, y) in shown.iter().chain(&me).chain(player.iter()) {
        grow(x, y);
    }
    for b in &breaches {
        grow(b.x as f32, b.y as f32);
    }
    let (tx0, ty0) = (x0.floor() as i32 - 6, y0.floor() as i32 - 6);
    let (tw, th) = (x1.ceil() as i32 + 7 - tx0, y1.ceil() as i32 + 7 - ty0);

    let catalog = TileCatalog::load_dir(Path::new(&args[2])).unwrap_or_else(|e| panic!("tile definitions: {e}"));
    let chunks = load_map_window(Path::new(&args[1]), &catalog, tx0, ty0, tw, th).unwrap_or_else(|e| panic!("map: {e}"));
    let mut store = ChunkStore::new(true);
    for c in chunks {
        store.insert(c);
    }

    let s = (1600.0 / tw.max(th) as f32).clamp(4.0, 28.0);
    let (ml, mt) = (20.0f32, 150.0f32);
    let px = |x: f32| ml + (x - tx0 as f32) * s;
    let py = |y: f32| mt + (y - ty0 as f32) * s;
    // Square, so macOS's square thumbnail (the PNG) crops nothing.
    let side = (ml * 2.0 + tw as f32 * s).max(mt + th as f32 * s + 20.0).max(1100.0);
    let (wpx, hpx) = (side, side);
    let mut svg = String::new();
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{wpx:.0}\" height=\"{hpx:.0}\" viewBox=\"0 0 {wpx:.0} {hpx:.0}\" font-family=\"Menlo, monospace\">\n<rect width=\"100%\" height=\"100%\" fill=\"#0d1117\"/>\n"
    );

    // Floor tiles, run-length per row (the column past the end closes the last run).
    for ty in ty0..ty0 + th {
        let mut run: Option<(i32, &str)> = None;
        for tx in tx0..=tx0 + tw {
            let fill = if tx == tx0 + tw {
                ""
            } else {
                let f = store.tile_flags(tx, ty, floor);
                if !tile_walkable(f) {
                    "#2b313b"
                } else if f & TILE_INDOOR != 0 {
                    "#1c2533"
                } else {
                    "#151a21"
                }
            };
            if let Some((start, f)) = run {
                if f == fill {
                    continue;
                }
                let _ = writeln!(
                    svg,
                    "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" fill=\"{f}\"/>",
                    px(start as f32),
                    py(ty as f32),
                    (tx - start) as f32 * s,
                    s
                );
            }
            run = Some((tx, fill));
        }
    }
    // Walls, doors and windows on each tile's north and west edges.
    let sw = (s * 0.16).max(1.0);
    for ty in ty0..ty0 + th {
        for tx in tx0..tx0 + tw {
            let f = store.tile_flags(tx, ty, floor);
            for (north, wall, door, win) in [(true, TILE_WALL_N, TILE_DOOR_N, TILE_WIN_N), (false, TILE_WALL_W, TILE_DOOR_W, TILE_WIN_W)] {
                let colour = if f & door != 0 {
                    "#c98a3a"
                } else if f & win != 0 {
                    "#6ec6ff"
                } else if f & wall != 0 {
                    "#c9d1d9"
                } else {
                    continue;
                };
                let (a, b) = if north { ((tx + 1) as f32, ty as f32) } else { (tx as f32, (ty + 1) as f32) };
                let w = if colour == "#c9d1d9" { sw } else { sw * 1.6 };
                let _ = writeln!(
                    svg,
                    "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{colour}\" stroke-width=\"{w:.1}\" stroke-linecap=\"square\"/>",
                    px(tx as f32),
                    py(ty as f32),
                    px(a),
                    py(b)
                );
            }
        }
    }
    // Knox zombie tracks.
    for (k, (id, t)) in tracks.iter().enumerate() {
        let c = PALETTE[k % PALETTE.len()];
        let pts: String = t.iter().filter(|p| p.3 == floor).map(|&(_, x, y, _)| format!("{:.1},{:.1} ", px(x), py(y))).collect();
        let _ = writeln!(svg, "<polyline points=\"{pts}\" fill=\"none\" stroke=\"{c}\" stroke-width=\"{:.1}\" stroke-opacity=\"0.85\"/>", (s * 0.1).max(1.0));
        if let (Some(a), Some(b)) = (t.first(), t.last()) {
            let _ = writeln!(svg, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{:.1}\" fill=\"none\" stroke=\"{c}\" stroke-width=\"2\"/>", px(a.1), py(a.2), s * 0.35);
            let _ = writeln!(svg, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{:.1}\" fill=\"{c}\"/>", px(b.1), py(b.2), s * 0.3);
            let _ = writeln!(svg, "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"{c}\" font-size=\"{:.0}\">z{id}</text>", px(b.1) + s * 0.4, py(b.2) - s * 0.3, (s * 0.7).max(10.0));
        }
    }
    // Where the client showed them.
    for &(x, y) in &shown {
        let _ = writeln!(svg, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{:.1}\" fill=\"#ffffff\" fill-opacity=\"0.7\"/>", px(x), py(y), (s * 0.06).max(0.8));
    }
    // The player.
    if !me.is_empty() {
        let pts: String = me.iter().map(|&(x, y)| format!("{:.1},{:.1} ", px(x), py(y))).collect();
        let _ = writeln!(svg, "<polyline points=\"{pts}\" fill=\"none\" stroke=\"#58d68d\" stroke-width=\"{:.1}\"/>", (s * 0.12).max(1.0));
    }
    if let Some(&(x, y)) = me.last().or(player.as_ref()) {
        let _ = writeln!(svg, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{:.1}\" fill=\"#58d68d\" stroke=\"#0d1117\" stroke-width=\"2\"/>", px(x), py(y), s * 0.4);
        let _ = writeln!(svg, "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"#58d68d\" font-size=\"{:.0}\">player</text>", px(x) + s * 0.5, py(y) + s * 0.8, (s * 0.7).max(10.0));
    }
    // Client edge lines: thumps, then crossings (one mark per edge and kind).
    let mid = |x: i32, y: i32, north: bool| if north { (px(x as f32 + 0.5), py(y as f32)) } else { (px(x as f32), py(y as f32 + 0.5)) };
    let mut marked = std::collections::HashSet::new();
    let (mut closed, mut passed) = (0u32, 0u32);
    for e in &edges {
        let opening = e.label.starts_with("window") || e.label.starts_with("door") || breaches.iter().any(|b| b.x == e.x && b.y == e.y && b.north == e.north);
        if !opening {
            continue;
        }
        let is_closed = e.label == "window intact" || e.label == "door closed";
        let kind = if e.tag == "thump" { "thump" } else if is_closed { "closed" } else { "passed" };
        if kind == "closed" {
            closed += 1;
        } else if kind == "passed" {
            passed += 1;
        }
        if !marked.insert((e.x, e.y, e.north, kind)) {
            continue;
        }
        let (cx, cy) = mid(e.x, e.y, e.north);
        let r = s * 0.28;
        match kind {
            "thump" => {
                let _ = writeln!(svg, "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" fill=\"#ff9f40\"/>", cx - r * 0.6, cy - r * 0.6, r * 1.2, r * 1.2);
            }
            "closed" => {
                let _ = writeln!(
                    svg,
                    "<path d=\"M{:.1} {:.1}L{:.1} {:.1}M{:.1} {:.1}L{:.1} {:.1}\" stroke=\"#ff3b30\" stroke-width=\"3\"/>",
                    cx - r,
                    cy - r,
                    cx + r,
                    cy + r,
                    cx - r,
                    cy + r,
                    cx + r,
                    cy - r
                );
            }
            _ => {
                let _ = writeln!(svg, "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"none\" stroke=\"#58d68d\" stroke-width=\"3\"/>");
            }
        }
    }
    // Server breaches.
    for b in &breaches {
        let (cx, cy) = mid(b.x, b.y, b.north);
        let ok = matches!(b.outcome.as_str(), "smashed" | "destroyed" | "already");
        let c = if ok { "#3fb950" } else { "#ff3b30" };
        let _ = writeln!(svg, "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{:.1}\" fill=\"none\" stroke=\"{c}\" stroke-width=\"3\" stroke-dasharray=\"6 3\"/>", s * 0.9);
        let _ = writeln!(
            svg,
            "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"{c}\" font-size=\"{:.0}\">{} {} {} {}</text>",
            cx + s * 1.0,
            cy - s * 0.6,
            (s * 0.6).max(11.0),
            b.what,
            if b.north { "N" } else { "W" },
            b.outcome,
            clock(b.ms)
        );
    }
    // Header.
    let positions: usize = tracks.values().map(Vec::len).sum();
    let name = Path::new(&args[3]).parent().and_then(|p| p.file_name()).map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let lines = [
        format!("knox-runmap {name}: floor {floor}, window {tw}x{th} tiles at ({tx0},{ty0}), north up, {s:.0} px per tile"),
        format!(
            "server: {} Knox zombies, {positions} positions; client: {} shown-zombie dots, {} player points, door/window crossings passable {passed}, closed {closed}; breaches {}",
            tracks.len(),
            shown.len(),
            me.len(),
            breaches.len()
        ),
        "walls grey, doors brown, windows blue; indoor floor dark blue; unwalkable darkest. Tracks: hollow ring = first, dot = last.".to_string(),
        "client: white dots = where it showed Knox's zombies; orange square = thumped; green ring = crossed passable; red X = crossed CLOSED.".to_string(),
        "server breach: dashed ring, green = the game's window/door was broken too, red = not.".to_string(),
    ];
    for (k, l) in lines.iter().enumerate() {
        let _ = writeln!(svg, "<text x=\"20\" y=\"{}\" fill=\"#c9d1d9\" font-size=\"{}\">{}</text>", 28 + k * 24, if k == 0 { 18 } else { 14 }, l);
    }
    svg.push_str("</svg>\n");

    let out = out.unwrap_or_else(|| Path::new(&args[3]).with_file_name("runmap.svg"));
    std::fs::write(&out, &svg).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    println!("wrote {} ({} KB)", out.display(), svg.len() / 1024);
    let ql = Path::new("/usr/bin/qlmanage");
    if ql.exists()
        && let Some(dir) = out.parent()
    {
        let r = std::process::Command::new(ql).args(["-t", "-s", "2000", "-o"]).arg(dir).arg(&out).output();
        let made = dir.join(format!("{}.png", out.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())));
        if r.is_ok() && made.exists() {
            let png = out.with_extension("png");
            if std::fs::rename(&made, &png).is_ok() {
                println!("wrote {}", png.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server breach line parses; a line without one, or a cut one, does not.
    #[test]
    fn breach_lines_parse() {
        let b = parse_breach(
            "[ferric] INFO  [mod] knox-ferric: knox zombies: breach window W at 10720,10630,0 unix_ms 1795965606965: smashed (game before window_intact, after window_destroyed)",
        )
        .unwrap();
        assert_eq!((b.what.as_str(), b.x, b.y, b.north, b.ms, b.outcome.as_str()), ("window", 10720, 10630, false, 1795965606965, "smashed"));
        assert_eq!(clock(b.ms), "15:20:06Z");
        assert!(parse_breach("knox zombies: 6 on UDP port 27443").is_none());
        assert!(parse_breach("breach window W at 10720,10630 unix_ms 1: smashed").is_none());
    }
}
