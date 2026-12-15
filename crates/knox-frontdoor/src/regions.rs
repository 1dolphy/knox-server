//! Multi-region 2D map routing, persistent returning-player directory, and per-IP handshake
//! rate limiting for `knox-frontdoor`.
//!
//! Pure safe Rust, standard library only.

#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// One region server's axis-aligned map slice `[x0, x1) x [y0, y1)` in Project Zomboid tile
/// coordinates. Outer edges may be `f32::NEG_INFINITY` / `f32::INFINITY`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionRect {
    pub backend: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl RegionRect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    /// Euclidean distance outside this rectangle (`0.0` when inside or on the boundary).
    pub fn outside_dist(&self, x: f32, y: f32) -> f32 {
        let dx = if x < self.x0 {
            self.x0 - x
        } else if x > self.x1 {
            x - self.x1
        } else {
            0.0
        };
        let dy = if y < self.y0 {
            self.y0 - y
        } else if y > self.y1 {
            y - self.y1
        } else {
            0.0
        };
        dx.hypot(dy)
    }
}

/// 2D map partition across `N >= 2` region servers.
#[derive(Clone, Debug, PartialEq)]
pub struct RegionMap {
    pub rects: Vec<RegionRect>,
}

impl RegionMap {
    /// Legacy two-server vertical split along `x = split_x`: backend 0 west, backend 1 east.
    pub fn split_x(split_x: f32) -> Self {
        Self {
            rects: vec![
                RegionRect {
                    backend: 0,
                    x0: f32::NEG_INFINITY,
                    y0: f32::NEG_INFINITY,
                    x1: split_x,
                    y1: f32::INFINITY,
                },
                RegionRect {
                    backend: 1,
                    x0: split_x,
                    y0: f32::NEG_INFINITY,
                    x1: f32::INFINITY,
                    y1: f32::INFINITY,
                },
            ],
        }
    }

    /// Builds a `(xs.len() + 1) x (ys.len() + 1)` grid of region rectangles in row-major order
    /// (west-to-east, north-to-south). `xs` and `ys` must be strictly increasing finite floats.
    pub fn grid(xs: &[f32], ys: &[f32]) -> Result<Self, String> {
        for (name, arr) in [("x", xs), ("y", ys)] {
            for w in arr.windows(2) {
                if !(w[0].is_finite() && w[1].is_finite() && w[0] < w[1]) {
                    return Err(format!("{name} splits must be finite and strictly increasing"));
                }
            }
            if let Some(&v) = arr.first() {
                if !v.is_finite() {
                    return Err(format!("{name} splits must be finite"));
                }
            }
        }
        let cols = xs.len() + 1;
        let rows = ys.len() + 1;
        if cols * rows < 2 {
            return Err("region grid needs at least one x or y split (>= 2 regions)".into());
        }
        let mut rects = Vec::with_capacity(cols * rows);
        let mut backend = 0usize;
        for r in 0..rows {
            let y0 = if r == 0 { f32::NEG_INFINITY } else { ys[r - 1] };
            let y1 = if r + 1 == rows { f32::INFINITY } else { ys[r] };
            for c in 0..cols {
                let x0 = if c == 0 { f32::NEG_INFINITY } else { xs[c - 1] };
                let x1 = if c + 1 == cols { f32::INFINITY } else { xs[c] };
                rects.push(RegionRect { backend, x0, y0, x1, y1 });
                backend += 1;
            }
        }
        Ok(Self { rects })
    }

    /// Parses `--region-grid "X1,X2;Y1,Y2"` (either side may be empty, e.g. `"7400;"` or `"7400;6000"`).
    pub fn parse_grid(spec: &str) -> Result<Self, String> {
        let (x_part, y_part) = spec
            .split_once(';')
            .ok_or_else(|| format!("--region-grid {spec:?}: expected \"X1,X2;Y1,Y2\" (semicolon required)"))?;
        let parse_list = |s: &str| -> Result<Vec<f32>, String> {
            let s = s.trim();
            if s.is_empty() {
                return Ok(Vec::new());
            }
            s.split(',')
                .map(|t| t.trim().parse::<f32>().map_err(|e| format!("bad split {t:?}: {e}")))
                .collect()
        };
        let xs = parse_list(x_part)?;
        let ys = parse_list(y_part)?;
        Self::grid(&xs, &ys)
    }

    /// Parses one `--region "BACKEND:X0,Y0,X1,Y1"` where `-inf` / `inf` denote open edges.
    pub fn parse_rect(spec: &str) -> Result<RegionRect, String> {
        let (b_str, coords) = spec
            .split_once(':')
            .ok_or_else(|| format!("--region {spec:?}: expected BACKEND:X0,Y0,X1,Y1"))?;
        let backend: usize = b_str.trim().parse().map_err(|e| format!("bad backend in {spec:?}: {e}"))?;
        let parts: Vec<&str> = coords.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(format!("--region {spec:?}: expected 4 coordinates X0,Y0,X1,Y1"));
        }
        let p = |s: &str| -> Result<f32, String> {
            match s {
                "-inf" | "-INF" => Ok(f32::NEG_INFINITY),
                "inf" | "+inf" | "INF" | "+INF" => Ok(f32::INFINITY),
                _ => s.parse::<f32>().map_err(|e| format!("bad coord {s:?}: {e}")),
            }
        };
        let (x0, y0, x1, y1) = (p(parts[0])?, p(parts[1])?, p(parts[2])?, p(parts[3])?);
        if !(x0 < x1 && y0 < y1) {
            return Err(format!("--region {spec:?}: require x0 < x1 and y0 < y1"));
        }
        Ok(RegionRect { backend, x0, y0, x1, y1 })
    }

    pub fn owner(&self, x: f32, y: f32) -> Option<usize> {
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        self.rects.iter().find(|r| r.contains(x, y)).map(|r| r.backend)
    }

    /// For a player currently on backend `cur` at `(x, y)`, returns the nearest target region
    /// backend and signed distance `past` across the shared border:
    /// - `past > 0.0`: the player is already `past` tiles inside `target`'s side of `cur`'s border.
    /// - `past <= 0.0`: the player is still inside `cur`, `-past` tiles away from the nearest
    ///   neighboring region `target`.
    pub fn border_target(&self, cur: usize, x: f32, y: f32) -> Option<(usize, f32)> {
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        let cur_rect = self.rects.iter().find(|r| r.backend == cur)?;
        if let Some(other) = self.owner(x, y) {
            if other != cur {
                return Some((other, cur_rect.outside_dist(x, y)));
            }
        }
        // Inside `cur_rect`: inspect every finite edge of `cur_rect` to find the nearest neighbor.
        const EPS: f32 = 0.05;
        let candidates = [
            cur_rect.x0.is_finite().then_some((x - cur_rect.x0, cur_rect.x0 - EPS, y)),
            cur_rect.x1.is_finite().then_some((cur_rect.x1 - x, cur_rect.x1 + EPS, y)),
            cur_rect.y0.is_finite().then_some((y - cur_rect.y0, x, cur_rect.y0 - EPS)),
            cur_rect.y1.is_finite().then_some((cur_rect.y1 - y, x, cur_rect.y1 + EPS)),
        ];
        let mut best: Option<(usize, f32)> = None;
        for cand in candidates.into_iter().flatten() {
            let (dist, px, py) = cand;
            if let Some(nb) = self.owner(px, py) {
                if nb != cur {
                    let past = -dist;
                    if best.is_none_or(|(_, bp)| past > bp) {
                        best = Some((nb, past));
                    }
                }
            }
        }
        best
    }

    /// Returns the shared vertical split `x` if this map is a 2-region vertical split (west/east).
    pub fn vertical_split_x(&self) -> Option<f32> {
        if self.rects.len() == 2
            && self.rects[0].x1.is_finite()
            && self.rects[1].x0.is_finite()
            && (self.rects[0].x1 - self.rects[1].x0).abs() < 1e-3
        {
            Some(self.rects[0].x1)
        } else {
            None
        }
    }

    /// Updates a 2-region vertical split border live in place. Returns `false` for non-vertical layouts.
    pub fn set_vertical_split_x(&mut self, new_x: f32) -> bool {
        if !new_x.is_finite() || self.vertical_split_x().is_none() {
            return false;
        }
        self.rects[0].x1 = new_x;
        self.rects[1].x0 = new_x;
        true
    }
}

/// Dynamic load-aware sliding border balancer for 2-region clusters.
///
/// When one side of a vertical split holds more than `imbalance_ratio` of active players (with at
/// least `min_players` total), smoothly slides the border toward the population median X in
/// bounded steps (`max_step_tiles`) at most once per `cooldown_ms` so existing hysteresis, dwell,
/// vehicle deferral, and `border_at_once` pacing migrate players seamlessly without spikes.
#[derive(Clone, Debug)]
pub struct DynamicBalancer {
    pub enabled: bool,
    pub min_players: usize,
    pub imbalance_ratio: f32,
    pub max_step_tiles: f32,
    pub min_split_x: f32,
    pub max_split_x: f32,
    pub cooldown_ms: u64,
    pub last_shift_ms: u64,
    pub shifts: u64,
}

impl Default for DynamicBalancer {
    fn default() -> Self {
        Self {
            enabled: false,
            min_players: 8,
            imbalance_ratio: 0.65,
            max_step_tiles: 300.0,
            min_split_x: 2_000.0,
            max_split_x: 14_000.0,
            cooldown_ms: 30_000,
            last_shift_ms: 0,
            shifts: 0,
        }
    }
}

impl DynamicBalancer {
    pub fn maybe_rebalance(
        &mut self,
        now_ms: u64,
        map: &mut RegionMap,
        player_xs: &[f32],
    ) -> Option<(f32, f32)> {
        if !self.enabled || player_xs.len() < self.min_players {
            return None;
        }
        if self.shifts > 0 && now_ms.saturating_sub(self.last_shift_ms) < self.cooldown_ms {
            return None;
        }
        let cur_x = map.vertical_split_x()?;
        let mut xs: Vec<f32> = player_xs.iter().copied().filter(|x| x.is_finite()).collect();
        if xs.len() < self.min_players {
            return None;
        }
        let west = xs.iter().filter(|&&x| x < cur_x).count();
        let east = xs.len() - west;
        let heavy_share = west.max(east) as f32 / xs.len() as f32;
        if heavy_share < self.imbalance_ratio {
            return None;
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        let median = xs[xs.len() / 2];
        let delta = (median - cur_x).clamp(-self.max_step_tiles, self.max_step_tiles);
        let next_x = (cur_x + delta).clamp(self.min_split_x, self.max_split_x);
        if (next_x - cur_x).abs() < 25.0 {
            return None;
        }
        if map.set_vertical_split_x(next_x) {
            self.last_shift_ms = now_ms;
            self.shifts += 1;
            Some((cur_x, next_x))
        } else {
            None
        }
    }
}

/// Persistent `username -> last_backend` directory so returning players reconnect directly to
/// the region server holding their latest saved character row.
pub struct PlayerHomeStore {
    path: Option<PathBuf>,
    map: HashMap<String, usize>,
    dirty: bool,
}

impl PlayerHomeStore {
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut map = HashMap::new();
        if let Some(ref p) = path {
            if let Ok(text) = std::fs::read_to_string(p) {
                for line in text.lines() {
                    if let Some((user, b_str)) = line.split_once('\t') {
                        if !user.is_empty() && !user.contains('\n') && !user.contains('\r') {
                            if let Ok(b) = b_str.trim().parse::<usize>() {
                                map.insert(user.to_string(), b);
                            }
                        }
                    }
                }
            }
        }
        Self { path, map, dirty: false }
    }

    pub fn get(&self, username: &str) -> Option<usize> {
        self.map.get(username).copied()
    }

    pub fn set(&mut self, username: &str, backend: usize) -> bool {
        if username.is_empty() || username.contains('\t') || username.contains('\n') || username.contains('\r') {
            return false;
        }
        if self.map.get(username) == Some(&backend) {
            return false;
        }
        self.map.insert(username.to_string(), backend);
        self.dirty = true;
        true
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Atomically writes the directory to disk (`path.tmp` -> `rename`) when dirty.
    pub fn flush(&mut self) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let Some(ref path) = self.path else {
            self.dirty = false;
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = tmp_path(path);
        {
            let mut f = std::fs::File::create(&tmp)?;
            let mut entries: Vec<(&String, &usize)> = self.map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (u, b) in entries {
                writeln!(f, "{u}\t{b}")?;
            }
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        self.dirty = false;
        Ok(())
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

/// Sliding-window per-source-IP rate limiter for unconnected / handshake datagrams so a single
/// flooding host cannot exhaust RakNet's 1,024 peer slots.
pub struct HandshakeLimiter {
    max_per_window: usize,
    window_ms: u64,
    limit_loopback: bool,
    by_ip: HashMap<Ipv4Addr, VecDeque<u64>>,
    pub dropped: u64,
}

impl HandshakeLimiter {
    pub fn new(max_per_window: usize, window_ms: u64, limit_loopback: bool) -> Self {
        Self {
            max_per_window,
            window_ms: window_ms.max(100),
            limit_loopback,
            by_ip: HashMap::new(),
            dropped: 0,
        }
    }

    /// Returns `true` if a new-peer datagram from `ip` at time `now_ms` should be admitted.
    pub fn allow(&mut self, ip: Ipv4Addr, now_ms: u64) -> bool {
        if self.max_per_window == 0 || (!self.limit_loopback && ip.is_loopback()) {
            return true;
        }
        // Periodically prune stale IPs if table grows large under distributed floods.
        if self.by_ip.len() > 8192 {
            let cutoff = now_ms.saturating_sub(self.window_ms);
            self.by_ip.retain(|_, q| {
                while q.front().is_some_and(|&t| t < cutoff) {
                    q.pop_front();
                }
                !q.is_empty()
            });
        }
        let cutoff = now_ms.saturating_sub(self.window_ms);
        let q = self.by_ip.entry(ip).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= self.max_per_window {
            self.dropped += 1;
            return false;
        }
        q.push_back(now_ms);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_split_matches_legacy_signed_distance() {
        let rm = RegionMap::split_x(7400.0);
        assert_eq!(rm.owner(7399.0, 6000.0), Some(0));
        assert_eq!(rm.owner(7400.0, 6000.0), Some(1));
        assert_eq!(rm.border_target(0, 7395.0, 6000.0), Some((1, -5.0)));
        assert_eq!(rm.border_target(0, 7404.0, 6000.0), Some((1, 4.0)));
        assert_eq!(rm.border_target(1, 7406.0, 6000.0), Some((0, -6.0)));
        assert_eq!(rm.border_target(1, 7396.0, 6000.0), Some((0, 4.0)));
    }

    #[test]
    fn quad_grid_routes_all_four_directions_and_corners() {
        // 2x2 grid: NW=0, NE=1, SW=2, SE=3 split at x=7400, y=6000.
        let rm = RegionMap::parse_grid("7400;6000").unwrap();
        assert_eq!(rm.rects.len(), 4);
        assert_eq!(rm.owner(7000.0, 5000.0), Some(0));
        assert_eq!(rm.owner(8000.0, 5000.0), Some(1));
        assert_eq!(rm.owner(7000.0, 7000.0), Some(2));
        assert_eq!(rm.owner(8000.0, 7000.0), Some(3));

        // Player on NW (0) approaching east edge (4 tiles away) vs south edge (100 tiles away).
        assert_eq!(rm.border_target(0, 7396.0, 5900.0), Some((1, -4.0)));
        // Player on NW (0) approaching south edge (3 tiles away) -> prepares SW (2).
        assert_eq!(rm.border_target(0, 7300.0, 5997.0), Some((2, -3.0)));
        // Player on NW (0) crosses south into SW (2) by 4 tiles -> crosses to 2.
        assert_eq!(rm.border_target(0, 7300.0, 6004.0), Some((2, 4.0)));
        // Player on NW (0) crosses diagonally into SE (3) -> crosses directly to 3!
        let (target, past) = rm.border_target(0, 7403.0, 6004.0).unwrap();
        assert_eq!(target, 3);
        assert!((past - 5.0).abs() < 1e-4, "expected hypot(3,4)=5, got {past}");
    }

    #[test]
    fn player_home_store_persists_atomically_across_restarts() {
        let dir = std::env::temp_dir().join(format!("knox-fd-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("homes.tsv");
        {
            let mut s = PlayerHomeStore::load(Some(path.clone()));
            assert!(s.set("alice", 1));
            assert!(s.set("bob", 3));
            assert!(!s.set("alice", 1)); // idempotent
            assert!(!s.set("bad\tname", 0)); // sanitized
            s.flush().unwrap();
        }
        let s2 = PlayerHomeStore::load(Some(path.clone()));
        assert_eq!(s2.get("alice"), Some(1));
        assert_eq!(s2.get("bob"), Some(3));
        assert_eq!(s2.get("charlie"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handshake_limiter_blocks_flooding_ip_without_blocking_others() {
        let mut lim = HandshakeLimiter::new(4, 1_000, true);
        let attacker = Ipv4Addr::new(198, 51, 100, 7);
        let player = Ipv4Addr::new(198, 51, 100, 8);
        for i in 0..4 {
            assert!(lim.allow(attacker, 100 + i));
        }
        assert!(!lim.allow(attacker, 200), "5th handshake in window must be dropped");
        assert_eq!(lim.dropped, 1);
        // Legitimate player from another IP is unaffected.
        assert!(lim.allow(player, 200));
        // After window expires, attacker can connect again.
        assert!(lim.allow(attacker, 1_200));
    }

    #[test]
    fn dynamic_balancer_slides_border_toward_hotspot_and_respects_cooldown() {
        let mut map = RegionMap::split_x(7400.0);
        let mut bal = DynamicBalancer {
            enabled: true,
            min_players: 8,
            imbalance_ratio: 0.65,
            max_step_tiles: 300.0,
            cooldown_ms: 10_000,
            ..DynamicBalancer::default()
        };

        // Control: balanced 50/50 split -> no shift!
        let balanced = [6000.0, 6200.0, 6500.0, 7000.0, 8000.0, 9000.0, 10000.0, 11000.0];
        assert!(bal.maybe_rebalance(1_000, &mut map, &balanced).is_none());

        // Hotspot: 10 players raiding Louisville (~12,700) vs 2 in Riverside (~6,400) -> slides east by 300 tiles!
        let mut raid = vec![6400.0, 6500.0];
        raid.extend((0..10).map(|i| 12500.0 + i as f32 * 40.0));
        let (old, new) = bal.maybe_rebalance(20_000, &mut map, &raid).expect("must shift east");
        assert_eq!((old, new), (7400.0, 7700.0));
        assert_eq!(map.vertical_split_x(), Some(7700.0));

        // Negative control: second attempt within cooldown MUST be suppressed.
        assert!(bal.maybe_rebalance(25_000, &mut map, &raid).is_none());

        // After cooldown expires, shifts another bounded 300-tile step toward median.
        let (old2, new2) = bal.maybe_rebalance(31_000, &mut map, &raid).expect("must shift again");
        assert_eq!((old2, new2), (7700.0, 8000.0));
        assert_eq!(bal.shifts, 2);
    }
}
