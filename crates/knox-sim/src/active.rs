//! Tier-1 Active Zombie kernel: perception (DDA LOS + `knox-horde::Terrain` occlusion),
//! deterministic crowd separation, wall/door/window collision & thumping, stairs, and melee bite.

use knox_horde::World as HordeWorld;
use knox_horde::ground::walkable as ground_walkable;
use knox_world::math::{db_attenuation, length2, mix64, sin_cos_det, unit_f32};
use knox_world::{ChunkStore, EdgeKey, RayMode, TILE_STAIRS, has_line_of_sight, ray_crossings};

use crate::config::SimConfig;
use crate::flow::FlowFields;
use crate::entities::{
    ActiveSoA, ActiveStepOut, EMPTY_SLOT, KIND_CRAWLER, KIND_SPRINTER, PFLAG_ALIVE,
    PFLAG_CROUCHING, PlayerSoA, SoundEvent, ZSTATE_CHASING, ZSTATE_CRAWLING, ZSTATE_IDLE,
    ZSTATE_INVESTIGATING, ZSTATE_RAGDOLL_DOWN, ZSTATE_SHAMBLING, ZSTATE_STAGGERED, ZSTATE_THUMPING,
    hash_cell2d, kind_speed,
};

#[inline]
pub fn world_walkable_at(world: &HordeWorld, x: f32, y: f32) -> bool {
    ground_walkable(world.ground.class_at(x, y))
}

#[allow(clippy::too_many_arguments)]
pub fn compute_active_zombie(
    i: usize,
    active: &ActiveSoA,
    players: &PlayerSoA,
    chunks: &ChunkStore,
    world: &HordeWorld,
    sounds: &[SoundEvent],
    flow: &FlowFields,
    cfg: &SimConfig,
    tick_key: u64,
    night: f32,
    rain: f32,
    fog: f32,
) -> ActiveStepOut {
    let ox = active.x[i];
    let oy = active.y[i];
    let mut z = active.z[i];
    let kind = active.kind[i];
    let nid = active.id[i];
    let mut state = active.state[i];
    let mut timer = active.timer[i];
    let mut goal_x = active.goal_x[i];
    let mut goal_y = active.goal_y[i];
    let mut target_player = active.target_player[i];

    let mut out = ActiveStepOut {
        x: ox,
        y: oy,
        vx: 0.0,
        vy: 0.0,
        goal_x,
        goal_y,
        z,
        state,
        timer,
        target_player,
        player_damage: 0,
        has_edge_hit: false,
        edge_hit: EdgeKey {
            tx: 0,
            ty: 0,
            z: 0,
            north: false,
        },
    };

    // Knocked-down zombies stay down until their recovery timer expires.
    if state == ZSTATE_RAGDOLL_DOWN {
        if timer > 1 {
            out.timer = timer - 1;
            return out;
        }
        timer = 0;
        state = if kind == KIND_CRAWLER {
            ZSTATE_CRAWLING
        } else {
            ZSTATE_IDLE
        };
    }

    if state == ZSTATE_STAGGERED {
        if timer > 1 {
            out.timer = timer - 1;
            return out;
        }
        timer = 0;
        state = if kind == KIND_CRAWLER {
            ZSTATE_CRAWLING
        } else {
            ZSTATE_IDLE
        };
    }

    let rng_base = mix64(tick_key ^ (nid as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));

    // 1. Visual & proximity perception of players via 8x8 player chunk spatial hash
    let sight_r = cfg.zombie_sight_radius * (1.0 - 0.35 * fog) * (1.0 - 0.25 * night);
    let sight_r2 = sight_r * sight_r;
    let mut best_p = u16::MAX;
    let mut best_d2 = sight_r2;

    if (target_player as usize) < players.n
        && (players.flags[target_player as usize] & PFLAG_ALIVE != 0)
    {
        let p = target_player as usize;
        let dx = players.x[p] - ox;
        let dy = players.y[p] - oy;
        let d2 = dx * dx + dy * dy;
        let dz = (players.z[p] - z).abs();
        if dz <= 1 && d2 <= sight_r2 * 1.25 {
            let recheck_los = ((nid as u64 ^ tick_key) & 3) == 0;
            if (dz == 0
                && (d2 <= 9.0
                    || !recheck_los
                    || has_line_of_sight(chunks, (ox, oy), (players.x[p], players.y[p]), z as i32)))
                || (dz == 1 && d2 <= 36.0)
            {
                best_p = target_player;
                best_d2 = d2;
            }
        }
    }

    if best_p == u16::MAX && ((nid as u64 ^ tick_key) & 3 == 0) && players.n > 0 {
        let cx_lo = ((ox - sight_r).floor() as i32) >> 7;
        let cx_hi = ((ox + sight_r).floor() as i32) >> 7;
        let cy_lo = ((oy - sight_r).floor() as i32) >> 7;
        let cy_hi = ((oy + sight_r).floor() as i32) >> 7;
        for gcy in cy_lo..=cy_hi {
            for gcx in cx_lo..=cx_hi {
                let b = hash_cell2d(gcx, gcy);
                let mut cur = players.demote_grid.head[b];
                while cur != EMPTY_SLOT {
                    let p = cur as usize;
                    cur = players.demote_grid.next[p];
                    if players.demote_grid.cell_x[p] != gcx
                        || players.demote_grid.cell_y[p] != gcy
                        || (players.flags[p] & PFLAG_ALIVE == 0)
                    {
                        continue;
                    }
                    let dz = (players.z[p] - z).abs();
                    if dz > 1 {
                        continue;
                    }
                    let crouch_scale = if players.flags[p] & PFLAG_CROUCHING != 0 {
                        0.55
                    } else {
                        1.0
                    };
                    let dx = players.x[p] - ox;
                    let dy = players.y[p] - oy;
                    let d2 = dx * dx + dy * dy;
                    if d2 < best_d2 * crouch_scale * crouch_scale {
                        let visible = d2 <= 6.25
                            || (dz == 0
                                && has_line_of_sight(
                                    chunks,
                                    (ox, oy),
                                    (players.x[p], players.y[p]),
                                    z as i32,
                                ));
                        if visible {
                            best_d2 = d2;
                            best_p = p as u16;
                        }
                    }
                }
            }
        }
    }

    if best_p != u16::MAX {
        let p = best_p as usize;
        target_player = best_p;
        goal_x = players.x[p];
        goal_y = players.y[p];
        state = if kind == KIND_CRAWLER {
            ZSTATE_CRAWLING
        } else {
            ZSTATE_CHASING
        };
        timer = 240;
    } else {
        target_player = u16::MAX;
        let hear_mask = 1.0 - cfg.rain_sound_mask * rain;
        let mut heard_loudest = 0.0f32;
        let can_hear_now = !(state == ZSTATE_INVESTIGATING && timer > 330);
        if can_hear_now {
            for snd in sounds {
                let dx = snd.x - ox;
                let dy = snd.y - oy;
                let d2 = dx * dx + dy * dy;
                let max_r = snd.radius * hear_mask;
                if d2 > max_r * max_r {
                    continue;
                }
                let dist = d2.sqrt();
                if max_r - dist <= heard_loudest {
                    continue;
                }
                let mut db_loss =
                    world.terrain.occlusion(snd.x, snd.y, ox, oy) * cfg.db_per_built_block;
                if dist <= 32.0 {
                    let walls = ray_crossings(
                        chunks,
                        (snd.x, snd.y),
                        (ox, oy),
                        z as i32,
                        RayMode::Physical,
                        4,
                    );
                    db_loss += walls as f32 * 4.5;
                }
                if snd.z != z {
                    db_loss += (snd.z - z).unsigned_abs() as f32 * 6.0;
                }
                let eff_r = max_r * db_attenuation(db_loss);
                if dist < eff_r {
                    let score = eff_r - dist;
                    if score > heard_loudest {
                        heard_loudest = score;
                        goal_x = snd.x;
                        goal_y = snd.y;
                        state = if kind == KIND_CRAWLER {
                            ZSTATE_CRAWLING
                        } else {
                            ZSTATE_INVESTIGATING
                        };
                        timer = 360;
                    }
                }
            }
        }

        if timer > 0 {
            timer -= 1;
        } else if matches!(
            state,
            ZSTATE_CHASING | ZSTATE_INVESTIGATING | ZSTATE_THUMPING
        ) {
            state = if kind == KIND_CRAWLER {
                ZSTATE_CRAWLING
            } else {
                ZSTATE_IDLE
            };
        }

        if state == ZSTATE_IDLE && unit_f32(rng_base) < 0.012 * (1.0 + 0.5 * night) {
            let ang = unit_f32(mix64(rng_base ^ 0xA5A5)) * core::f32::consts::TAU;
            let (s, c) = sin_cos_det(ang);
            goal_x = ox + c * 6.0;
            goal_y = oy + s * 6.0;
            state = ZSTATE_SHAMBLING;
            timer = 180;
        }
    }

    // 2. Melee bite/scratch check when adjacent to target player on same floor
    if best_p != u16::MAX {
        let p = best_p as usize;
        if players.z[p] == z && best_d2 <= 0.78 * 0.78 {
            if (nid as u64 + tick_key) % 30 == 0 {
                out.player_damage = if kind == KIND_SPRINTER { 12 } else { 8 };
            }
            out.state = state;
            out.timer = timer;
            out.goal_x = goal_x;
            out.goal_y = goal_y;
            out.target_player = target_player;
            return out;
        }
    }

    // 3. Deterministic local crowd separation (up to 6 neighbors in same 8x8 chunk)
    let mut sep_x = 0.0f32;
    let mut sep_y = 0.0f32;
    let zcx = active.grid.cell_x[i];
    let zcy = active.grid.cell_y[i];
    let bucket = hash_cell2d(zcx, zcy);
    let mut cur = active.grid.head[bucket];
    let mut checked = 0u32;
    while cur != EMPTY_SLOT && checked < 6 {
        let j = cur as usize;
        cur = active.grid.next[j];
        if j == i
            || active.z[j] != z
            || active.grid.cell_x[j] != zcx
            || active.grid.cell_y[j] != zcy
        {
            continue;
        }
        checked += 1;
        let rx = ox - active.x[j];
        let ry = oy - active.y[j];
        let d2 = rx * rx + ry * ry;
        if d2 > 1e-5 && d2 < 0.56 {
            let d = d2.sqrt();
            let push = (0.75 - d).max(0.0) / d;
            sep_x += rx * push;
            sep_y += ry * push;
        }
    }

    // 4. Kinematics + tile collision + door/window thumping + stair traversal
    let moving = matches!(
        state,
        ZSTATE_SHAMBLING
            | ZSTATE_CHASING
            | ZSTATE_INVESTIGATING
            | ZSTATE_CRAWLING
            | ZSTATE_THUMPING
    );
    let mut nx = ox;
    let mut ny = oy;
    let mut vx = 0.0f32;
    let mut vy = 0.0f32;

    if moving {
        let dx = goal_x - ox;
        let dy = goal_y - oy;
        let dist = length2(dx, dy);
        if dist > 0.15 {
            let night_mul = 1.0 + (cfg.night_speed - 1.0) * night;
            let state_mul = if state == ZSTATE_SHAMBLING { 0.45 } else { 1.0 };
            let spd = kind_speed(kind) * night_mul * state_mul;
            // Around walls: follow the target player's flow field when the straight line is
            // not the shortest way (chasing it, or investigating a sound right next to it).
            let mut want = (dx / dist, dy / dist);
            let flow_p = if best_p != u16::MAX {
                Some(best_p as usize)
            } else {
                let hp = active.near_player_hint[i] as usize;
                (hp < players.n && {
                    let ex = goal_x - players.x[hp];
                    let ey = goal_y - players.y[hp];
                    ex * ex + ey * ey <= 9.0
                })
                .then_some(hp)
            };
            let flow_dir = flow_p.and_then(|p| flow.steer(p, ox, oy, z));
            if let Some(d) = flow_dir
                && d.0 * want.0 + d.1 * want.1 < core::f32::consts::FRAC_1_SQRT_2
            {
                want = d;
            }
            let mut dir_x = want.0 + sep_x * 0.9;
            let mut dir_y = want.1 + sep_y * 0.9;
            let dlen = length2(dir_x, dir_y);
            if dlen > 1e-5 {
                dir_x /= dlen;
                dir_y /= dlen;
            }
            vx = dir_x * spd;
            vy = dir_y * spd;
            let try_x = ox + vx * cfg.dt;
            let try_y = oy + vy * cfg.dt;

            let tx0 = ox.floor() as i32;
            let ty0 = oy.floor() as i32;
            let tx1 = try_x.floor() as i32;
            let ty1 = try_y.floor() as i32;

            let ground_ok = |wx: f32, wy: f32, wz: i8| -> bool {
                if wz == 0 {
                    world_walkable_at(world, wx, wy)
                        && chunks.can_step_tile(tx0, ty0, wx.floor() as i32, wy.floor() as i32, 0)
                } else {
                    chunks.can_step_tile(tx0, ty0, wx.floor() as i32, wy.floor() as i32, wz as i32)
                }
            };

            // Straight step blocked but the flow field knows a way: take its step instead.
            let flow_step = flow_dir.and_then(|d| {
                let fx = ox + d.0 * spd * cfg.dt;
                let fy = oy + d.1 * spd * cfg.dt;
                let same = fx.floor() as i32 == tx0 && fy.floor() as i32 == ty0;
                (same || ground_ok(fx, fy, z)).then_some((fx, fy, d))
            });
            if (tx0 == tx1 && ty0 == ty1) || ground_ok(try_x, try_y, z) {
                nx = try_x;
                ny = try_y;
                if state == ZSTATE_THUMPING {
                    state = ZSTATE_CHASING;
                }
            } else if let Some((fx, fy, d)) = flow_step {
                nx = fx;
                ny = fy;
                vx = d.0 * spd;
                vy = d.1 * spd;
            } else if tx0 != tx1 && ground_ok(try_x, oy, z) {
                nx = try_x;
                vy = 0.0;
            } else if ty0 != ty1 && ground_ok(ox, try_y, z) {
                ny = try_y;
                vx = 0.0;
            } else {
                vx = 0.0;
                vy = 0.0;
                if let Some(edge) = chunks.blocking_edge(tx0, ty0, tx1, ty1, z as i32)
                    && matches!(state, ZSTATE_CHASING | ZSTATE_INVESTIGATING | ZSTATE_THUMPING)
                {
                    state = ZSTATE_THUMPING;
                    if (nid as u64 + tick_key) % 15 == 0 {
                        out.has_edge_hit = true;
                        out.edge_hit = edge;
                    }
                }
            }

            if best_p != u16::MAX {
                let p_z = players.z[best_p as usize];
                if p_z != z {
                    let cur_flags =
                        chunks.tile_flags(nx.floor() as i32, ny.floor() as i32, z as i32);
                    if cur_flags & TILE_STAIRS != 0 {
                        let next_z = if p_z > z { z + 1 } else { z - 1 };
                        if chunks.tile_flags(nx.floor() as i32, ny.floor() as i32, next_z as i32)
                            != 0
                        {
                            z = next_z;
                        }
                    }
                }
            }
        } else if state == ZSTATE_SHAMBLING || state == ZSTATE_INVESTIGATING {
            state = if kind == KIND_CRAWLER {
                ZSTATE_CRAWLING
            } else {
                ZSTATE_IDLE
            };
        }
    }

    out.x = nx;
    out.y = ny;
    out.vx = vx;
    out.vy = vy;
    out.goal_x = goal_x;
    out.goal_y = goal_y;
    out.z = z;
    out.state = state;
    out.timer = timer;
    out.target_player = target_player;
    out
}
