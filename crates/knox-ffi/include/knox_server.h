#ifndef KNOX_SERVER_H
#define KNOX_SERVER_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define KNOX_FFI_ABI_VERSION 1u

typedef struct KnoxServer KnoxServer;

typedef struct KnoxInputC {
    uint32_t player_id;
    uint32_t seq;
    float move_x;
    float move_y;
    float aim_rad;
    float aim_pitch;
    uint16_t actions;
    uint8_t door_north;
    uint8_t _pad;
} KnoxInputC;

typedef struct KnoxTickMetricsC {
    uint64_t tick;
    uint32_t players;
    uint32_t active_zombies;
    uint32_t hordes;
    uint64_t horde_zombies;
    uint32_t vehicles_awake;
    uint32_t shots_fired;
    uint32_t headshots;
    uint32_t zombies_killed;
    uint32_t promoted;
    uint32_t demoted;
} KnoxTickMetricsC;

uint32_t knox_ffi_abi_version(void);

KnoxServer *knox_server_new_open(uint32_t tiles_side, uint64_t seed, uint32_t threads);
KnoxServer *knox_server_from_world_file(const char *path_utf8, uint64_t seed, uint32_t threads);
void knox_server_free(KnoxServer *srv);

uint64_t knox_server_seed_hordes(KnoxServer *srv, uint64_t total);
int32_t knox_server_upsert_player(KnoxServer *srv, uint32_t player_id, float x, float y, int8_t z);
int32_t knox_server_remove_player(KnoxServer *srv, uint32_t player_id);
int32_t knox_server_submit_input(KnoxServer *srv, const KnoxInputC *input);
int32_t knox_server_emit_sound(KnoxServer *srv, float x, float y, int8_t z, float radius);
int32_t knox_server_step(KnoxServer *srv, KnoxTickMetricsC *out_metrics);
uint64_t knox_server_state_hash(const KnoxServer *srv);
int32_t knox_server_audit(const KnoxServer *srv);

#ifdef __cplusplus
}
#endif

#endif /* KNOX_SERVER_H */
