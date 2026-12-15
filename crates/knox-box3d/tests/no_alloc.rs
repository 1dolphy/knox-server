//! `Box3dWorld::step` must not touch the heap once the world is built.
//! A counting allocator (this test binary only) counts calls made by the current thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use knox_box3d::{Box3dWorld, Quat, Shape3d, Vec3};
use knox_world::ChunkStore;
use knox_world::chunk::{TILE_FLOOR, TILE_WALL_W};

thread_local! {
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: forwards every call unchanged to the system allocator; only bumps a thread-local counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        CALLS.with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        CALLS.with(|c| c.set(c.get() + 1));
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        CALLS.with(|c| c.set(c.get() + 1));
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn calls() -> u64 {
    CALLS.with(|c| c.get())
}

#[test]
fn step_makes_zero_allocator_calls_with_a_control() {
    let mut chunks = ChunkStore::new(true);
    for y in 0..20 {
        chunks.set_tile_flags(30, y, 0, TILE_FLOOR | TILE_WALL_W);
    }
    let mut w = Box3dWorld::with_capacity(256, 4);
    for k in 0..120 {
        let x = (k % 10) as f32 * 1.3;
        let y = (k / 10) as f32 * 1.3;
        let shape = if k % 3 == 0 {
            Shape3d::Sphere { radius: 0.4 }
        } else {
            Shape3d::Box { half_extents: Vec3::new(0.5, 0.4, 0.3) }
        };
        w.spawn_body(Vec3::new(x, y, 0.5 + (k % 4) as f32), Quat::from_yaw(k as f32 * 0.4), 15.0, shape);
    }
    let v = w.spawn_sedan(20.0, 5.0, 0.0, 0.0).unwrap();
    w.vehicles[v].control(1.0, 0.1, 0.0);
    // Warm up so every buffer reaches its working size.
    for _ in 0..30 {
        w.step(1.0 / 60.0, &chunks);
    }
    let before = calls();
    let mut contacts = 0u64;
    for _ in 0..300 {
        let m = w.step(1.0 / 60.0, &chunks);
        contacts += m.contact_points as u64;
        assert_eq!(m.dropped_contacts, 0);
    }
    let during = calls() - before;
    assert!(contacts > 1000, "the bodies were really in contact ({contacts} contact points)");
    assert_eq!(during, 0, "allocator calls during 300 steps");

    // Control: the counter does see an allocation made on this thread.
    let before = calls();
    let v: Vec<u64> = std::hint::black_box(Vec::with_capacity(16));
    drop(v);
    assert!(calls() - before >= 1, "control: the counting allocator counts");
}
