//! Everything a host may tune, each with a default and the range it is accepted in. One list:
//! the struct, the text form (`key=value` lines), the save format and the C interface all come
//! from it, so none can fall out of step with the others.

macro_rules! settings {
    ($( $(#[$doc:meta])* $name:ident = $default:expr, $lo:expr, $hi:expr; )*) => {
        #[derive(Debug, Clone, Copy, PartialEq)]
        pub struct Settings {
            $( $(#[$doc])* pub $name: f32, )*
        }

        impl Default for Settings {
            fn default() -> Self {
                Settings { $( $name: $default, )* }
            }
        }

        impl Settings {
            /// Every setting: name, default, least and greatest accepted value.
            pub const KEYS: &'static [(&'static str, f32, f32, f32)] = &[ $( (stringify!($name), $default, $lo, $hi), )* ];

            pub fn get(&self, key: &str) -> Option<f32> {
                match key {
                    $( stringify!($name) => Some(self.$name), )*
                    _ => None,
                }
            }

            /// Sets one value. Refuses an unknown name, a value that is not a number, and a
            /// value outside the setting's range; nothing changes when it refuses.
            pub fn set(&mut self, key: &str, value: f32) -> Result<(), String> {
                match key {
                    $( stringify!($name) => {
                        if !($lo..=$hi).contains(&value) {
                            return Err(format!("{key} = {value} is outside {}..={}", $lo, $hi));
                        }
                        self.$name = value;
                        Ok(())
                    } )*
                    _ => Err(format!("no setting called {key}")),
                }
            }

            /// How many settings there are.
            pub const COUNT: usize = Self::KEYS.len();

            /// The values in the order of [`Settings::KEYS`].
            pub fn values(&self) -> [f32; Self::COUNT] {
                [ $( self.$name, )* ]
            }
        }
    };
}

settings! {
    /// Seconds of game time per tick. A horde moves at most 0.85 of a ground patch per tick
    /// (3.4 tiles on the real map), so with the default speeds anything up to 3 is exact.
    dt = 1.0, 0.01, 60.0;
    /// Walking speeds, tiles per second, on a road.
    roam_speed = 0.35, 0.0, 5.0;
    investigate_speed = 0.9, 0.0, 5.0;
    migrate_speed = 0.6, 0.0, 5.0;
    /// A horde larger than this splits in two (a mega-horde is exempt).
    max_horde = 300.0, 2.0, 100000.0;
    /// Each horde has a size of its own it will not merge beyond, fixed for its life, somewhere
    /// between this and `max_horde`: so hordes come in all sizes.
    min_cap = 20.0, 1.0, 100000.0;
    /// Chance that a horde of 16 or more leaves a tenth to two fifths of itself behind when it
    /// sets off for a place, and again when it arrives: so hordes do not only ever grow.
    shed_chance = 0.3, 0.0, 1.0;
    /// Hordes closer than this, doing the same thing, merge.
    merge_radius = 3.0, 0.0, 30.0;
    /// Decibels a sound loses crossing one fully built 16-tile patch.
    db_per_built_cell = 6.0, 0.0, 60.0;
    /// For worlds made from the coarse built grid alone: built over more than this is a building.
    blocked_above = 0.6, 0.0, 1.0;
    /// Chance per tick that an idle horde starts to roam, and a roaming one stops.
    restlessness = 0.02, 0.0, 1.0;
    /// Seconds a horde lingers where a sound came from.
    linger = 60.0, 0.0, 86400.0;
    /// Hours a horde stays at a place before it thinks of leaving: least and most.
    stay_min_hours = 2.0, 0.0, 1000.0;
    stay_max_hours = 48.0, 0.0, 5000.0;
    /// Chance per hour that a horde with no place of its own sets off for one.
    migrate_chance_per_hour = 0.02, 0.0, 1.0;
    /// A place this near (tiles) or this far is an unlikely destination.
    dest_min = 600.0, 0.0, 100000.0;
    dest_max = 4000.0, 0.0, 100000.0;
    /// Zombies a place of weight 1 holds before it counts as full.
    poi_capacity = 4000.0, 1.0, 10000000.0;
    /// Night, in hours of the clock. Hordes are more restless and faster at night.
    night_start = 21.0, 0.0, 24.0;
    night_end = 5.0, 0.0, 24.0;
    night_activity = 2.0, 0.1, 10.0;
    night_speed = 1.2, 0.1, 5.0;
    /// Share of a sound's reach that heavy rain takes away.
    rain_mask = 0.5, 0.0, 1.0;
    /// Mega-hordes: the first day they may form, the chance per hourly check, how many
    /// maximum-size hordes must be travelling through one cell, how long one lasts, how many
    /// at once, and their speed relative to an ordinary migrant.
    mega_first_day = 7.0, 0.0, 100000.0;
    mega_chance = 0.2, 0.0, 1.0;
    mega_convoy = 3.0, 1.0, 100.0;
    mega_lifetime_hours = 48.0, 0.1, 10000.0;
    mega_max = 3.0, 0.0, 64.0;
    mega_speed = 0.8, 0.1, 3.0;
    /// A besieged zone draws hordes within this many tiles; chance per minute; seconds a horde
    /// presses before it loses interest.
    siege_radius = 150.0, 0.0, 2000.0;
    siege_chance_per_minute = 0.05, 0.0, 1.0;
    siege_seconds = 600.0, 0.0, 864000.0;
    /// Zombies are handed to the game between these distances from a player, never nearer.
    spawn_min = 35.0, 0.0, 1000.0;
    spawn_max = 90.0, 1.0, 2000.0;
    /// Newcomers walking in at the map's edge: per hour when the map is empty, falling to none
    /// at the target population; and the size of each group. Zero per hour turns it off.
    replenish_per_hour = 0.0, 0.0, 1000000.0;
    replenish_target = 0.0, 0.0, 100000000.0;
    replenish_group = 20.0, 1.0, 10000.0;
    /// Ticks a horde that is going somewhere (a place, a noise, a base's edge) may be blocked or
    /// forced aside before it gives the idea up.
    stuck_limit = 120.0, 1.0, 30000.0;
}

impl Settings {
    /// Named starting points. `None` for a name that is not one of [`Settings::PRESETS`].
    pub fn preset(name: &str) -> Option<Settings> {
        let d = Settings::default();
        match name {
            "default" => Some(d),
            // few, slow, settled: the countryside stays quiet
            "quiet" => Some(Settings { roam_speed: 0.25, migrate_speed: 0.45, restlessness: 0.01, stay_min_hours: 12.0, stay_max_hours: 168.0, migrate_chance_per_hour: 0.005, mega_first_day: 30.0, mega_chance: 0.1, mega_max: 1.0, ..d }),
            // always on the move, large hordes early
            "relentless" => Some(Settings { roam_speed: 0.45, migrate_speed: 0.8, investigate_speed: 1.1, stay_min_hours: 1.0, stay_max_hours: 12.0, migrate_chance_per_hour: 0.1, mega_first_day: 2.0, mega_chance: 0.4, mega_max: 5.0, night_activity: 3.0, ..d }),
            _ => None,
        }
    }

    pub const PRESETS: &'static [&'static str] = &["default", "quiet", "relentless"];

    /// `key=value` lines, in the order of [`Settings::KEYS`].
    pub fn to_text(&self) -> String {
        Settings::KEYS.iter().map(|(k, ..)| format!("{k}={}\n", self.get(k).unwrap())).collect()
    }

    /// Applies `key=value` lines (blank lines and `#` comments allowed) on top of `self`. A
    /// line `preset=name` starts again from that preset. Refuses the whole text on the first
    /// line it cannot accept, naming the line; `self` is unchanged when it refuses.
    pub fn apply_text(&mut self, text: &str) -> Result<(), String> {
        let mut next = *self;
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or_else(|| format!("line {}: expected key=value", n + 1))?;
            let (key, value) = (key.trim(), value.trim());
            if key == "preset" {
                next = Settings::preset(value).ok_or_else(|| format!("line {}: no preset called {value}", n + 1))?;
                continue;
            }
            let v: f32 = value.parse().map_err(|_| format!("line {}: {value} is not a number", n + 1))?;
            next.set(key, v).map_err(|e| format!("line {}: {e}", n + 1))?;
        }
        *self = next;
        Ok(())
    }

    /// Rebuilds settings from values in the order of [`Settings::KEYS`]; every value must be in
    /// range and the count must match.
    pub fn from_values(values: &[f32]) -> Result<Settings, String> {
        if values.len() != Settings::KEYS.len() {
            return Err(format!("{} settings where {} are expected", values.len(), Settings::KEYS.len()));
        }
        let mut s = Settings::default();
        for ((k, ..), v) in Settings::KEYS.iter().zip(values) {
            s.set(k, *v)?;
        }
        Ok(s)
    }
}
