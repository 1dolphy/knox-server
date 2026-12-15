//! The game's door or window on one tile edge, read or broken through JNI. Shared by knox-ferric
//! (the server breaks what Knox's zombies broke) and knox-client (the client logs what its own
//! world shows where a Knox zombie crosses or thumps), so both read the edge the same way.
//!
//! An edge is Knox's `EdgeKey`: the north (`north`) or west side of tile `(x, y)` on floor `z`.
//! In the game the object on that side belongs to square `(x, y, z)`, and
//! `IsoGridSquare.getDoorOrWindow(north)` returns it: an `IsoDoor` or `IsoWindow` whose `north`
//! matches, or a player-built `IsoThumpable` door or window (42.22.2 `javap -c`).

use crate::jni::{Env, FieldId, JObject, JValue, MethodId};

/// What the game shows on an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeObj {
    /// No door or window (a destroyed door is removed from its square).
    Nothing,
    Window { smashed: bool, open: bool, destroyed: bool },
    Door { open: bool, destroyed: bool },
    /// A player-built door or window (`IsoThumpable`), left alone.
    Thumpable,
}

impl EdgeObj {
    /// A walker can pass: nothing there, an open or smashed window, an open or destroyed door.
    pub fn passable(self) -> bool {
        match self {
            EdgeObj::Nothing => true,
            EdgeObj::Window { smashed, open, destroyed } => smashed || open || destroyed,
            EdgeObj::Door { open, destroyed } => open || destroyed,
            EdgeObj::Thumpable => false,
        }
    }

    /// `kind state` for a log line.
    pub fn label(self) -> &'static str {
        match self {
            EdgeObj::Nothing => "none -",
            EdgeObj::Window { destroyed: true, .. } => "window destroyed",
            EdgeObj::Window { smashed: true, .. } => "window smashed",
            EdgeObj::Window { open: true, .. } => "window open",
            EdgeObj::Window { .. } => "window intact",
            EdgeObj::Door { destroyed: true, .. } => "door destroyed",
            EdgeObj::Door { open: true, .. } => "door open",
            EdgeObj::Door { .. } => "door closed",
            EdgeObj::Thumpable => "thumpable -",
        }
    }
}

/// What breaking an edge did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broke {
    /// `IsoWindow.smashWindow()`: on the server it tells every client and plays the sound.
    Smashed,
    /// `IsoDoor.destroy()`: drops the door's items and removes it from its square for every client.
    Destroyed,
    /// Already passable in the game (smashed or open window, open door): nothing done.
    Already,
    /// The square is not loaded.
    NoSquare,
    /// No door or window there (or a player-built one).
    NoObject,
    /// A Java exception (cleared).
    Failed,
}

/// Game members for edges, resolved once on the game thread.
pub struct EdgeIds {
    world_class: JObject,
    world_instance: FieldId,
    world_current_cell: FieldId,
    cell_get_grid_square: MethodId,
    square_door_or_window: MethodId,
    window_class: JObject,
    door_class: JObject,
    window_is_smashed: MethodId,
    window_is_open: MethodId,
    window_is_destroyed: MethodId,
    window_smash: MethodId,
    door_is_open: MethodId,
    door_is_destroyed: MethodId,
    door_destroy: MethodId,
}
// SAFETY: JNI global references and member IDs are valid on any thread; only the game thread uses
// them.
unsafe impl Send for EdgeIds {}

impl EdgeIds {
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending.
    pub unsafe fn resolve(env: Env) -> Option<Self> {
        unsafe {
            let world = env.load_class(c"zombie.iso.IsoWorld");
            let cell = env.load_class(c"zombie.iso.IsoCell");
            let square = env.load_class(c"zombie.iso.IsoGridSquare");
            let window = env.load_class(c"zombie.iso.objects.IsoWindow");
            let door = env.load_class(c"zombie.iso.objects.IsoDoor");
            let classes = [world, cell, square, window, door];
            if classes.iter().any(|c| c.is_null()) {
                env.take_exception();
                for c in classes.into_iter().filter(|c| !c.is_null()) {
                    env.delete_global_ref(c);
                }
                return None;
            }
            let ids = Self {
                world_class: world,
                world_instance: env.get_static_field_id(world, c"instance", c"Lzombie/iso/IsoWorld;"),
                world_current_cell: env.get_field_id(world, c"currentCell", c"Lzombie/iso/IsoCell;"),
                cell_get_grid_square: env.get_method_id(cell, c"getGridSquare", c"(III)Lzombie/iso/IsoGridSquare;"),
                square_door_or_window: env.get_method_id(square, c"getDoorOrWindow", c"(Z)Lzombie/iso/IsoObject;"),
                window_class: window,
                door_class: door,
                window_is_smashed: env.get_method_id(window, c"isSmashed", c"()Z"),
                window_is_open: env.get_method_id(window, c"isOpen", c"()Z"),
                window_is_destroyed: env.get_method_id(window, c"isDestroyed", c"()Z"),
                window_smash: env.get_method_id(window, c"smashWindow", c"()V"),
                door_is_open: env.get_method_id(door, c"isOpen", c"()Z"),
                door_is_destroyed: env.get_method_id(door, c"isDestroyed", c"()Z"),
                door_destroy: env.get_method_id(door, c"destroy", c"()V"),
            };
            env.delete_global_ref(cell);
            env.delete_global_ref(square);
            let methods = [
                ids.cell_get_grid_square,
                ids.square_door_or_window,
                ids.window_is_smashed,
                ids.window_is_open,
                ids.window_is_destroyed,
                ids.window_smash,
                ids.door_is_open,
                ids.door_is_destroyed,
                ids.door_destroy,
            ];
            if env.take_exception()
                || methods.iter().any(|m| m.is_null())
                || ids.world_instance.is_null()
                || ids.world_current_cell.is_null()
            {
                for c in [world, window, door] {
                    env.delete_global_ref(c);
                }
                return None;
            }
            Some(ids)
        }
    }

    /// The square at `(x, y, z)` (a local reference), or null when it is not loaded.
    ///
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending.
    pub unsafe fn square(&self, env: Env, x: i32, y: i32, z: i32) -> JObject {
        unsafe {
            let w = env.get_static_object_field(self.world_class, self.world_instance);
            if w.is_null() || env.take_exception() {
                return core::ptr::null_mut();
            }
            let c = env.get_object_field(w, self.world_current_cell);
            env.delete_local_ref(w);
            if c.is_null() || env.take_exception() {
                return core::ptr::null_mut();
            }
            let g = env.call_object(c, self.cell_get_grid_square, &[JValue { i: x }, JValue { i: y }, JValue { i: z }]);
            env.delete_local_ref(c);
            if env.take_exception() { core::ptr::null_mut() } else { g }
        }
    }

    /// The door or window on `square`'s north (`north`) or west side, and the object (a local
    /// reference, or null for `Nothing`; the caller deletes it). `None` after an exception.
    ///
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending; `square` a live
    /// `IsoGridSquare`.
    pub unsafe fn read(&self, env: Env, square: JObject, north: bool) -> Option<(EdgeObj, JObject)> {
        unsafe {
            let o = env.call_object(square, self.square_door_or_window, &[JValue { z: north as u8 }]);
            if env.take_exception() {
                return None;
            }
            if o.is_null() {
                return Some((EdgeObj::Nothing, o));
            }
            let obj = if env.is_instance_of(o, self.window_class) {
                EdgeObj::Window {
                    smashed: env.call_boolean(o, self.window_is_smashed, &[]),
                    open: env.call_boolean(o, self.window_is_open, &[]),
                    destroyed: env.call_boolean(o, self.window_is_destroyed, &[]),
                }
            } else if env.is_instance_of(o, self.door_class) {
                EdgeObj::Door { open: env.call_boolean(o, self.door_is_open, &[]), destroyed: env.call_boolean(o, self.door_is_destroyed, &[]) }
            } else {
                // `getDoorOrWindow` returns only those two or a player-built `IsoThumpable`.
                EdgeObj::Thumpable
            };
            if env.take_exception() {
                env.delete_local_ref(o);
                return None;
            }
            Some((obj, o))
        }
    }

    /// The edge as the game shows it at `(x, y, z)`; `None` when the square is not loaded or a
    /// call threw.
    ///
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending.
    pub unsafe fn look(&self, env: Env, x: i32, y: i32, z: i32, north: bool) -> Option<EdgeObj> {
        unsafe {
            let g = self.square(env, x, y, z);
            if g.is_null() {
                return None;
            }
            let r = self.read(env, g, north);
            env.delete_local_ref(g);
            r.map(|(obj, o)| {
                if !o.is_null() {
                    env.delete_local_ref(o);
                }
                obj
            })
        }
    }

    /// Breaks the window or door on the edge, as a zombie breaking it would look to every client.
    /// Also returns what was there before (`None` when it could not be read).
    ///
    /// # Safety
    /// `env` must be the game thread's `JNIEnv` (on the server: the main loop), with no exception
    /// pending.
    pub unsafe fn break_edge(&self, env: Env, x: i32, y: i32, z: i32, north: bool) -> (Broke, Option<EdgeObj>) {
        unsafe {
            let g = self.square(env, x, y, z);
            if g.is_null() {
                return (Broke::NoSquare, None);
            }
            let r = self.read(env, g, north);
            env.delete_local_ref(g);
            let Some((obj, o)) = r else {
                return (Broke::Failed, None);
            };
            let out = match obj {
                EdgeObj::Nothing | EdgeObj::Thumpable => Broke::NoObject,
                e if e.passable() => Broke::Already,
                EdgeObj::Window { .. } => {
                    env.call_void(o, self.window_smash, &[]);
                    if env.take_exception() { Broke::Failed } else { Broke::Smashed }
                }
                EdgeObj::Door { .. } => {
                    env.call_void(o, self.door_destroy, &[]);
                    if env.take_exception() { Broke::Failed } else { Broke::Destroyed }
                }
            };
            if !o.is_null() {
                env.delete_local_ref(o);
            }
            (out, Some(obj))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which game edges a walker passes. Controls: an intact window, a closed door and a
    /// player-built object block, and each label names its state.
    #[test]
    fn passable_edges_and_labels() {
        let intact = EdgeObj::Window { smashed: false, open: false, destroyed: false };
        assert!(!intact.passable());
        assert!(EdgeObj::Window { smashed: true, open: false, destroyed: false }.passable());
        assert!(EdgeObj::Window { smashed: false, open: true, destroyed: false }.passable());
        assert!(!EdgeObj::Door { open: false, destroyed: false }.passable());
        assert!(EdgeObj::Door { open: true, destroyed: false }.passable());
        assert!(EdgeObj::Nothing.passable());
        assert!(!EdgeObj::Thumpable.passable());
        assert_eq!(intact.label(), "window intact");
        assert_eq!(EdgeObj::Door { open: false, destroyed: true }.label(), "door destroyed");
        assert_eq!(EdgeObj::Nothing.label(), "none -");
    }
}
