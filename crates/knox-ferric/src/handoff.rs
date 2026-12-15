//! `KNOX_FERRIC_HANDOFF=1`: a cheaper hand-off between the filtering hooks and the stock loops,
//! through two small classes in knox-ferric's jar (`java/knox/ferric/Subset.java`,
//! `java/knox/ferric/Snapshot.java`).
//!
//! Before, a hook filled a reused `LinkedHashSet` with one JNI round trip per object it handed on
//! (`GetObjectArrayElement`, `LinkedHashSet.add`, `DeleteLocalRef`; about 37 µs per animal at 64
//! players), and read every snapshot element with about six JNI calls (`GetObjectArrayElement`,
//! up to four `IsInstanceOf`, two `GetFloatField`, `DeleteLocalRef`). Now:
//!
//! * [`Out`] owns one `knox.ferric.Subset`, a read-only `Set` view of the snapshot array: the
//!   loop's objects are written as indices with one `SetIntArrayRegion`, plus its count and an
//!   optional extra element. The loop iterates the same objects in the same order.
//! * [`Out::read`] runs `knox.ferric.Snapshot.read` once per snapshot: every element's kind
//!   ([`OTHER`] .. [`MOVING`]) and position, copied back with two array-region calls.
//! * [`Out::fill_list`] (the packer filter, whose stock field is an `ArrayList`) fills a list
//!   with `knox.ferric.Lists.fill` in one call.
//!
//! The classes come from the jar the probe builds next to the mod (`REDIRECT_JAR` in `lib.rs`);
//! if either is missing, [`Out::new`] returns `None` and the hooks keep the old path.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::jni::{Env, FieldId, JObject, JValue, MethodId};

/// `Snapshot` kinds (`Snapshot.java`).
pub const OTHER: i8 = 0;
pub const ANIMAL: i8 = 1;
pub const ZOMBIE: i8 = 2;
pub const CHARACTER: i8 = 3;
pub const MOVING: i8 = 4;

/// Elements whose `Snapshot.read` kind or position differed from the JNI reads (verify modes).
pub static VERIFY_MISMATCH: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_CHECKED: AtomicU64 = AtomicU64::new(0);
/// Hooks that set the hand-off up (`Out::new` succeeded): the LOS grid, the animal filter.
pub static LOS_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static ANIMAL_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static PACKER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Times a hook dropped the hand-off after a Java-side failure (it then reads the old way).
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);

struct Classes {
    c_subset: JObject,
    ctor: MethodId,
    fid_items: FieldId,
    fid_idx: FieldId,
    fid_n: FieldId,
    fid_extra: FieldId,
    c_snapshot: JObject,
    m_read: MethodId,
    m_read_some: MethodId,
    c_lists: JObject,
    m_fill: MethodId,
}

// SAFETY: global class references and JNI IDs, valid on every thread.
unsafe impl Send for Classes {}
unsafe impl Sync for Classes {}

static CLASSES: OnceLock<Option<Classes>> = OnceLock::new();

/// # Safety
/// `env` is the calling thread's, no exception pending.
unsafe fn classes(env: Env) -> Option<&'static Classes> {
    CLASSES
        .get_or_init(|| unsafe {
            let c_subset = env.load_class(c"knox.ferric.Subset");
            let c_snapshot = env.load_class(c"knox.ferric.Snapshot");
            let c_lists = env.load_class(c"knox.ferric.Lists");
            if c_subset.is_null() || c_snapshot.is_null() || c_lists.is_null() {
                env.delete_global_ref(c_subset);
                env.delete_global_ref(c_snapshot);
                env.delete_global_ref(c_lists);
                return None;
            }
            let c = Classes {
                c_subset,
                ctor: env.get_method_id(c_subset, c"<init>", c"()V"),
                fid_items: env.get_field_id(c_subset, c"items", c"[Ljava/lang/Object;"),
                fid_idx: env.get_field_id(c_subset, c"idx", c"[I"),
                fid_n: env.get_field_id(c_subset, c"n", c"I"),
                fid_extra: env.get_field_id(c_subset, c"extra", c"Ljava/lang/Object;"),
                c_snapshot,
                m_read: env.get_static_method_id(c_snapshot, c"read", c"([Ljava/lang/Object;I[B[F)V"),
                m_read_some: env.get_static_method_id(c_snapshot, c"readSome", c"([Ljava/lang/Object;[II[F)V"),
                c_lists,
                m_fill: env.get_static_method_id(c_lists, c"fill", c"(Ljava/util/ArrayList;[Ljava/lang/Object;[II)V"),
            };
            let ok = !c.ctor.is_null()
                && !c.fid_items.is_null()
                && !c.fid_idx.is_null()
                && !c.fid_n.is_null()
                && !c.fid_extra.is_null()
                && !c.m_read.is_null()
                && !c.m_read_some.is_null()
                && !c.m_fill.is_null();
            if env.take_exception() || !ok {
                env.delete_global_ref(c_subset);
                env.delete_global_ref(c_snapshot);
                env.delete_global_ref(c_lists);
                return None;
            }
            Some(c)
        })
        .as_ref()
}

/// One hook's `Subset` and its snapshot read buffers. All references are global and owned here
/// for the life of the process (one per hook).
pub struct Out {
    c: &'static Classes,
    subset: JObject,
    /// `subset.idx` (`int[]`) and its length.
    idx: JObject,
    idx_cap: usize,
    /// `byte[]` and `float[]` handed to `Snapshot.read`, for `read_cap` elements.
    kind_arr: JObject,
    xy_arr: JObject,
    read_cap: usize,
    /// What the last `read` copied back: `kind[i]`, `xy[2i]`, `xy[2i + 1]` for `i < read_len`.
    kind: Vec<i8>,
    xy: Vec<f32>,
    read_len: usize,
    /// `int[]` and `float[]` for [`Out::read_some`], for `some_cap` elements, and its result.
    some_idx: JObject,
    some_xy: JObject,
    some_cap: usize,
    some: Vec<f32>,
}

// SAFETY: global references only; used by the hook that owns it, on its own thread (checked
// by the hook as for the rest of its state).
unsafe impl Send for Out {}

impl Out {
    /// `None` if the jar's classes are not loadable (the hook then keeps the old path).
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending.
    pub unsafe fn new(env: Env) -> Option<Out> {
        unsafe {
            let c = classes(env)?;
            let local = env.new_object(c.c_subset, c.ctor, &[]);
            if local.is_null() || env.take_exception() {
                return None;
            }
            let subset = env.new_global_ref(local);
            env.delete_local_ref(local);
            let idx_local = env.get_object_field(subset, c.fid_idx);
            let idx_cap = if idx_local.is_null() { 0 } else { env.array_length(idx_local).max(0) as usize };
            let idx = env.new_global_ref(idx_local);
            env.delete_local_ref(idx_local);
            if env.take_exception() || idx.is_null() {
                env.delete_global_ref(subset);
                env.delete_global_ref(idx);
                return None;
            }
            Some(Out {
                c,
                subset,
                idx,
                idx_cap,
                kind_arr: core::ptr::null_mut(),
                xy_arr: core::ptr::null_mut(),
                read_cap: 0,
                kind: Vec::new(),
                xy: Vec::new(),
                read_len: 0,
                some_idx: core::ptr::null_mut(),
                some_xy: core::ptr::null_mut(),
                some_cap: 0,
                some: Vec::new(),
            })
        }
    }

    /// The `Set` to hand the loop (a global reference owned by `self`).
    pub fn set(&self) -> JObject {
        self.subset
    }

    /// Point the view at a new snapshot array (call after every rebuild, before [`Out::fill`]).
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending; `items` an `Object[]`.
    pub unsafe fn set_items(&mut self, env: Env, items: JObject) -> Result<(), ()> {
        unsafe {
            env.set_object_field(self.subset, self.c.fid_items, items);
            if env.take_exception() { Err(()) } else { Ok(()) }
        }
    }

    /// The view now holds `items[kept[0]], items[kept[1]], ..`, then `extra` if it is not null.
    /// `kept` must be strictly ascending indices into the array given to [`Out::set_items`], and
    /// `extra` not one of those elements.
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending; `extra` null or a live reference.
    pub unsafe fn fill(&mut self, env: Env, kept: &[u32], extra: JObject) -> Result<(), ()> {
        unsafe {
            self.write_idx(env, kept)?;
            env.set_int_field(self.subset, self.c.fid_n, kept.len() as i32);
            env.set_object_field(self.subset, self.c.fid_extra, extra);
            if env.take_exception() { Err(()) } else { Ok(()) }
        }
    }

    /// `Lists.fill(list, items, idx, kept.len())`: `list` (an `ArrayList`) becomes
    /// `items[kept[0]], items[kept[1]], ..` in one call.
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending; `list` an `ArrayList`, `items` an
    /// `Object[]` that every index in `kept` is inside.
    pub unsafe fn fill_list(&mut self, env: Env, list: JObject, items: JObject, kept: &[u32]) -> Result<(), ()> {
        unsafe {
            self.write_idx(env, kept)?;
            env.call_static_void(
                self.c.c_lists,
                self.c.m_fill,
                &[JValue { l: list }, JValue { l: items }, JValue { l: self.idx }, JValue { i: kept.len() as i32 }],
            );
            if env.take_exception() { Err(()) } else { Ok(()) }
        }
    }

    /// `kept` into `subset.idx` (grown first if it is too small), with one `SetIntArrayRegion`.
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending.
    unsafe fn write_idx(&mut self, env: Env, kept: &[u32]) -> Result<(), ()> {
        unsafe {
            if kept.len() > i32::MAX as usize || kept.iter().any(|&i| i > i32::MAX as u32) {
                return Err(());
            }
            if kept.len() > self.idx_cap {
                let cap = kept.len().next_power_of_two().max(256);
                let local = env.new_int_array(cap as i32);
                if local.is_null() || env.take_exception() {
                    return Err(());
                }
                env.set_object_field(self.subset, self.c.fid_idx, local);
                let global = env.new_global_ref(local);
                env.delete_local_ref(local);
                if global.is_null() || env.take_exception() {
                    return Err(());
                }
                env.delete_global_ref(self.idx);
                self.idx = global;
                self.idx_cap = cap;
            }
            // SAFETY: `u32` and `i32` have the same size and alignment, and every value was just
            // checked to be at most `i32::MAX`, so each reads as the same non-negative index.
            let as_i32 = core::slice::from_raw_parts(kept.as_ptr() as *const i32, kept.len());
            env.set_int_array_region(self.idx, 0, as_i32);
            if env.take_exception() { Err(()) } else { Ok(()) }
        }
    }

    /// `Snapshot.read(items, n, kind, xy)` and copy the result back; then [`Out::kind`] and
    /// [`Out::xy`] describe `items[0..n)`.
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending; `items` an `Object[]` of at least
    /// `n` elements.
    pub unsafe fn read(&mut self, env: Env, items: JObject, n: usize) -> Result<(), ()> {
        unsafe {
            // Bounded so `2 * cap` below stays far inside `i32` (no server has 2^28 objects).
            if n > 1 << 28 {
                return Err(());
            }
            if n > self.read_cap || self.kind_arr.is_null() {
                let cap = n.next_power_of_two().max(1024);
                let k = env.new_byte_array(cap as i32);
                let x = if k.is_null() { core::ptr::null_mut() } else { env.new_float_array(2 * cap as i32) };
                if k.is_null() || x.is_null() || env.take_exception() {
                    env.delete_local_ref(k);
                    env.delete_local_ref(x);
                    return Err(());
                }
                env.delete_global_ref(self.kind_arr);
                env.delete_global_ref(self.xy_arr);
                self.kind_arr = env.new_global_ref(k);
                self.xy_arr = env.new_global_ref(x);
                env.delete_local_ref(k);
                env.delete_local_ref(x);
                if self.kind_arr.is_null() || self.xy_arr.is_null() || env.take_exception() {
                    self.read_cap = 0;
                    return Err(());
                }
                self.read_cap = cap;
                self.kind.resize(cap, OTHER);
                self.xy.resize(2 * cap, 0.0);
            }
            self.read_len = 0;
            env.call_static_void(
                self.c.c_snapshot,
                self.c.m_read,
                &[JValue { l: items }, JValue { i: n as i32 }, JValue { l: self.kind_arr }, JValue { l: self.xy_arr }],
            );
            if env.take_exception() {
                return Err(());
            }
            env.get_byte_array_region(self.kind_arr, 0, &mut self.kind[..n]);
            env.get_float_array_region(self.xy_arr, 0, &mut self.xy[..2 * n]);
            if env.take_exception() {
                return Err(());
            }
            self.read_len = n;
            Ok(())
        }
    }

    /// `Snapshot.readSome`: the current position of `items[idx[j]]` for every `j`, as `x, y`
    /// pairs (NaN for an element that is no longer an `IsoMovingObject`). One call.
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending; `items` an `Object[]` that every
    /// index in `idx` is inside.
    pub unsafe fn read_some(&mut self, env: Env, items: JObject, idx: &[u32]) -> Result<&[f32], ()> {
        unsafe {
            let n = idx.len();
            if n > 1 << 28 || idx.iter().any(|&i| i > i32::MAX as u32) {
                return Err(());
            }
            if n > self.some_cap || self.some_idx.is_null() {
                let cap = n.next_power_of_two().max(256);
                let a = env.new_int_array(cap as i32);
                let x = if a.is_null() { core::ptr::null_mut() } else { env.new_float_array(2 * cap as i32) };
                if a.is_null() || x.is_null() || env.take_exception() {
                    env.delete_local_ref(a);
                    env.delete_local_ref(x);
                    return Err(());
                }
                env.delete_global_ref(self.some_idx);
                env.delete_global_ref(self.some_xy);
                self.some_idx = env.new_global_ref(a);
                self.some_xy = env.new_global_ref(x);
                env.delete_local_ref(a);
                env.delete_local_ref(x);
                if self.some_idx.is_null() || self.some_xy.is_null() || env.take_exception() {
                    self.some_cap = 0;
                    return Err(());
                }
                self.some_cap = cap;
                self.some.resize(2 * cap, 0.0);
            }
            // SAFETY: as in `write_idx`: same size and alignment, every value at most `i32::MAX`.
            let as_i32 = core::slice::from_raw_parts(idx.as_ptr() as *const i32, n);
            env.set_int_array_region(self.some_idx, 0, as_i32);
            env.call_static_void(
                self.c.c_snapshot,
                self.c.m_read_some,
                &[JValue { l: items }, JValue { l: self.some_idx }, JValue { i: n as i32 }, JValue { l: self.some_xy }],
            );
            if env.take_exception() {
                return Err(());
            }
            env.get_float_array_region(self.some_xy, 0, &mut self.some[..2 * n]);
            if env.take_exception() {
                return Err(());
            }
            Ok(&self.some[..2 * n])
        }
    }

    /// Kinds from the last [`Out::read`].
    pub fn kind(&self) -> &[i8] {
        &self.kind[..self.read_len]
    }

    /// Positions from the last [`Out::read`] (`x, y` per element; meaningful where the kind is not
    /// [`OTHER`]).
    pub fn xy(&self) -> &[f32] {
        &self.xy[..2 * self.read_len]
    }
}

/// The JNI classification the hooks used before, for one element: `moving`, then `animal`,
/// `zombie`, `character` (a null class is skipped). For the verify modes.
///
/// # Safety
/// `env` is the calling thread's, no exception pending; `o` null or a live reference.
pub unsafe fn jni_kind(env: Env, o: JObject, moving: JObject, animal: JObject, zombie: JObject, character: JObject) -> i8 {
    unsafe {
        if o.is_null() || !env.is_instance_of(o, moving) {
            OTHER
        } else if !animal.is_null() && env.is_instance_of(o, animal) {
            ANIMAL
        } else if !zombie.is_null() && env.is_instance_of(o, zombie) {
            ZOMBIE
        } else if !character.is_null() && env.is_instance_of(o, character) {
            CHARACTER
        } else {
            MOVING
        }
    }
}

/// Verify modes: compares the last [`Out::read`] with the JNI reads the hooks used before (kind
/// by `IsInstanceOf`, position by the `x` / `y` fields), element by element; counts into
/// [`VERIFY_CHECKED`] and [`VERIFY_MISMATCH`]. `animal` / `zombie` / `character` may be null for a
/// hook that does not tell them apart (then they read as [`MOVING`] on both sides).
///
/// # Safety
/// As [`Out::read`], called right after it on the same `items`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn verify_read(
    env: Env,
    out: &Out,
    items: JObject,
    moving: JObject,
    animal: JObject,
    zombie: JObject,
    character: JObject,
    fid_x: FieldId,
    fid_y: FieldId,
) {
    unsafe {
        let kinds = out.kind();
        let xy = out.xy();
        let mut bad = 0u64;
        for (i, &k) in kinds.iter().enumerate() {
            let o = env.array_element(items, i as i32);
            let jk = jni_kind(env, o, moving, animal, zombie, character);
            let read_k = if animal.is_null() && k != OTHER { MOVING } else { k };
            let mut same = jk == read_k;
            if same && jk != OTHER {
                let (x, y) = (env.get_float_field(o, fid_x), env.get_float_field(o, fid_y));
                same = x.to_bits() == xy[2 * i].to_bits() && y.to_bits() == xy[2 * i + 1].to_bits();
            }
            if !same {
                bad += 1;
            }
            env.delete_local_ref(o);
        }
        env.take_exception();
        VERIFY_CHECKED.fetch_add(kinds.len() as u64, Ordering::Relaxed);
        VERIFY_MISMATCH.fetch_add(bad, Ordering::Relaxed);
    }
}
