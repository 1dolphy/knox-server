use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use knox_horde::World as HordeWorld;
use knox_sim::{ACT_FIRE, KnoxSim, PlayerInput, SimConfig};
use knox_world::ChunkStore;

#[test]
fn c_host_and_rust_play_identical_session_to_same_bit_hash() {
    // 1. Run exact session in pure Rust (single-threaded)
    let world = Arc::new(HordeWorld::open(512));
    let mut sim = KnoxSim::new(world, ChunkStore::new(true), 0xCAFE1234, 1, SimConfig::default());
    assert_eq!(sim.seed_hordes(2_000, [0.70, 0.20, 0.05, 0.05]), 2_000);
    sim.upsert_player(1, 256.0, 256.0, 0).unwrap();
    for t in 0..30u32 {
        sim.submit_input(PlayerInput {
            player_id: 1,
            seq: t + 1,
            move_x: 0.5,
            move_y: -0.25,
            aim_rad: 1.0,
            aim_pitch: 0.0,
            actions: if t % 15 == 0 { ACT_FIRE } else { 0 },
            door_north: false,
        });
        sim.step();
    }
    sim.audit().unwrap();
    let rust_hash = sim.state_hash();

    // 2. Compile `tests/host.c` against `libknox_ffi` (which runs on 2 worker threads!) and verify equal hash!
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let target_dir = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join(profile);
    let static_lib = target_dir.join("libknox_ffi.a");
    if !static_lib.exists() {
        // Ensure staticlib artifact exists
        let status = Command::new("cargo")
            .args(["build", "-p", "knox-ffi"])
            .args(if cfg!(debug_assertions) {
                &[][..]
            } else {
                &["--release"][..]
            })
            .status()
            .expect("cargo build knox-ffi");
        assert!(status.success());
    }

    let c_bin = target_dir.join("knox_c_host_test");
    let status = Command::new("cc")
        .arg("-O2")
        .arg(manifest_dir.join("tests/host.c"))
        .arg(&static_lib)
        .arg("-lpthread")
        .arg("-ldl")
        .arg("-lm")
        .arg("-o")
        .arg(&c_bin)
        .status()
        .expect("invoke cc");
    assert!(status.success(), "C host failed to compile against knox_server.h");

    let out = Command::new(&c_bin).output().expect("run C host binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "C host exited with {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let c_hash: u64 = stdout
        .trim()
        .strip_prefix("C_HOST_HASH=")
        .expect("missing C_HOST_HASH")
        .parse()
        .unwrap();
    assert_eq!(
        c_hash, rust_hash,
        "C host (2 threads) and Rust host (1 thread) diverged!"
    );
}
