//! Tunable parameters for the 60 Hz server tick, active entity tier, vehicles, and horde tier.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimConfig {
    /// Simulation tick delta in seconds (`1.0 / 60.0` for 60 Hz).
    pub dt: f32,
    /// Maximum concurrent connected players pre-allocated in SoA storage.
    pub max_players: usize,
    /// Maximum active individual simulated zombies near players.
    pub max_active_zombies: usize,
    /// Maximum map-wide horde groups in `knox-horde`.
    pub max_hordes: usize,
    /// Server ticks between map-wide unseen horde ticks (`6` = 10 Hz unseen horde updates on 60 Hz server).
    pub horde_stride: u64,
    /// Player walking speed in tiles/s.
    pub player_walk_speed: f32,
    /// Player sprinting speed in tiles/s.
    pub player_sprint_speed: f32,
    /// Target cap of active zombies maintained per player before horde promotion pauses for them.
    pub per_player_active_cap: u16,
    /// Maximum zombies promoted from hordes per player per horde-step.
    pub per_player_promote_budget: u16,
    /// Inner promotion ring radius (never materialize closer than this to any player).
    pub promote_min_radius: f32,
    /// Outer promotion ring radius (hordes entering `promote_min..promote_max` materialize).
    pub promote_max_radius: f32,
    /// Hysteresis demotion radius (`> promote_max_radius`): active zombies beyond this from all players return to hordes.
    pub demote_radius: f32,
    /// Visual spotting range of an active zombie in tiles (daylight; scaled by fog/night).
    pub zombie_sight_radius: f32,
    /// Sound transmission loss in dB per 16-tile solid indoor block crossed.
    pub db_per_built_block: f32,
    /// Rain sound-masking factor (`0.0..=0.8`).
    pub rain_sound_mask: f32,
    /// Nighttime speed multiplier (`>= 1.0`).
    pub night_speed: f32,
    /// Maximum vehicles in the `knox-box3d` physics world.
    pub max_vehicles: usize,
    /// A vehicle must be moving at least this fast (m/s) for a hit to hurt a zombie; slower
    /// contact only pushes.
    pub vehicle_hit_min_speed: f32,
    /// Zombie hit points lost per (m/s)^2 of velocity change in a vehicle hit.
    pub vehicle_damage_per_dv2: f32,
    /// Route chasing zombies around walls with per-player flow fields (`flow.rs`).
    pub flow_fields: bool,
    /// Most flow fields alive at once (one per targeted player; extra players get none).
    pub flow_max_fields: usize,
    /// Most flow-field goal rebuilds per tick (new fields and moved players); the rest wait.
    pub flow_max_builds_per_tick: usize,
    /// Plain walls never break: zombies still thump them, but only doors and windows take
    /// damage. For a host whose own world cannot break a map wall (Project Zomboid's), so Knox's
    /// zombies never walk through a wall the game still shows standing.
    pub walls_hold: bool,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            dt: 1.0 / 60.0,
            max_players: 4_096,
            max_active_zombies: 131_072,
            max_hordes: 196_608,
            horde_stride: 6,
            player_walk_speed: 3.8,
            player_sprint_speed: 6.8,
            per_player_active_cap: 56,
            per_player_promote_budget: 12,
            promote_min_radius: 25.0,
            promote_max_radius: 85.0,
            demote_radius: 112.0,
            zombie_sight_radius: 28.0,
            db_per_built_block: 6.0,
            rain_sound_mask: 0.35,
            night_speed: 1.18,
            max_vehicles: 64,
            vehicle_hit_min_speed: 2.5,
            vehicle_damage_per_dv2: 1.2,
            flow_fields: true,
            flow_max_fields: 256,
            flow_max_builds_per_tick: 32,
            walls_hold: false,
        }
    }
}

impl SimConfig {
    /// Preset sized for extreme MMO single-node load: 2,000+ players, 100k+ active, 4M+ horde zombies.
    pub fn extreme_mmo() -> Self {
        Self {
            max_players: 4_096,
            max_active_zombies: 150_000,
            max_hordes: 240_000,
            per_player_active_cap: 55,
            per_player_promote_budget: 12,
            ..Self::default()
        }
    }
}
