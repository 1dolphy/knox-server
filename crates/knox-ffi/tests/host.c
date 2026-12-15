#include "../include/knox_server.h"
#include <math.h>
#include <stdio.h>
#include <inttypes.h>

int main(void) {
    if (knox_ffi_abi_version() != KNOX_FFI_ABI_VERSION) {
        return 2;
    }
    /* Negative controls: null pointers and NaNs must be rejected safely without crashing */
    if (knox_server_step(NULL, NULL) >= 0) {
        return 3;
    }
    if (knox_server_new_open(0, 123, 1) != NULL) {
        return 4;
    }

    KnoxServer *srv = knox_server_new_open(512, 0xCAFE1234ULL, 2);
    if (!srv) {
        return 5;
    }
    if (knox_server_upsert_player(srv, 99, NAN, 100.0f, 0) == 0) {
        return 6; /* NaN coordinate must be rejected */
    }
    uint64_t seeded = knox_server_seed_hordes(srv, 2000);
    if (seeded != 2000) {
        return 7;
    }
    if (knox_server_upsert_player(srv, 1, 256.0f, 256.0f, 0) != 0) {
        return 8;
    }

    KnoxTickMetricsC metrics;
    for (uint32_t t = 0; t < 30; t++) {
        KnoxInputC inp;
        inp.player_id = 1;
        inp.seq = t + 1;
        inp.move_x = 0.5f;
        inp.move_y = -0.25f;
        inp.aim_rad = 1.0f;
        inp.aim_pitch = 0.0f;
        inp.actions = (t % 15 == 0) ? (1u << 3) : 0u; /* ACT_FIRE */
        inp.door_north = 0;
        inp._pad = 0;
        if (knox_server_submit_input(srv, &inp) != 0) {
            return 9;
        }
        if (knox_server_step(srv, &metrics) != 0) {
            return 10;
        }
    }
    if (knox_server_audit(srv) != 0) {
        return 11;
    }
    uint64_t h = knox_server_state_hash(srv);
    knox_server_free(srv);
    knox_server_free(NULL);
    printf("C_HOST_HASH=%" PRIu64 "\n", h);
    return 0;
}
