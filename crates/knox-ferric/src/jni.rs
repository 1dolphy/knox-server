//! The few JNI functions knox-ferric calls, looked up by their index in the `JNIEnv` function
//! table. The indices are fixed by the JNI specification ("JNI Functions" lists each function's
//! index); `check_jni_indices.sh` checks every `IDX_*` below against a JDK's `include/jni.h`
//! (run by `check.sh` when a JDK is found).
//!
//! Everything here is a thin `unsafe` wrapper: the caller must pass the `JNIEnv` of the current
//! thread, valid references, and IDs that belong to the object's class, and must not call
//! anything but `exception_check` / `exception_clear` / `delete_*_ref` while an exception is
//! pending.

use core::ffi::{CStr, c_char, c_void};

pub type JObject = *mut c_void;
pub type FieldId = *mut c_void;
pub type MethodId = *mut c_void;

/// `jvalue`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union JValue {
    pub z: u8,
    pub s: i16,
    pub i: i32,
    pub f: f32,
    pub j: i64,
    pub l: JObject,
}

pub const IDX_FIND_CLASS: usize = 6;
pub const IDX_THROW: usize = 13;
pub const IDX_EXCEPTION_OCCURRED: usize = 15;
pub const IDX_EXCEPTION_CLEAR: usize = 17;
pub const IDX_NEW_GLOBAL_REF: usize = 21;
pub const IDX_DELETE_GLOBAL_REF: usize = 22;
pub const IDX_DELETE_LOCAL_REF: usize = 23;
pub const IDX_IS_SAME_OBJECT: usize = 24;
pub const IDX_NEW_LOCAL_REF: usize = 25;
pub const IDX_NEW_OBJECT_A: usize = 30;
pub const IDX_IS_INSTANCE_OF: usize = 32;
pub const IDX_GET_METHOD_ID: usize = 33;
pub const IDX_CALL_OBJECT_METHOD_A: usize = 36;
pub const IDX_CALL_BOOLEAN_METHOD_A: usize = 39;
pub const IDX_CALL_SHORT_METHOD_A: usize = 48;
pub const IDX_CALL_INT_METHOD_A: usize = 51;
pub const IDX_CALL_LONG_METHOD_A: usize = 54;
pub const IDX_CALL_FLOAT_METHOD_A: usize = 57;
pub const IDX_CALL_VOID_METHOD_A: usize = 63;
pub const IDX_GET_FIELD_ID: usize = 94;
pub const IDX_GET_OBJECT_FIELD: usize = 95;
pub const IDX_GET_BYTE_FIELD: usize = 97;
pub const IDX_GET_INT_FIELD: usize = 100;
pub const IDX_GET_FLOAT_FIELD: usize = 102;
pub const IDX_SET_OBJECT_FIELD: usize = 104;
pub const IDX_SET_SHORT_FIELD: usize = 108;
pub const IDX_SET_INT_FIELD: usize = 109;
pub const IDX_SET_FLOAT_FIELD: usize = 111;
pub const IDX_GET_STATIC_METHOD_ID: usize = 113;
pub const IDX_CALL_STATIC_OBJECT_METHOD_A: usize = 116;
pub const IDX_CALL_STATIC_INT_METHOD_A: usize = 131;
pub const IDX_CALL_STATIC_VOID_METHOD_A: usize = 143;
pub const IDX_GET_STATIC_FIELD_ID: usize = 144;
pub const IDX_GET_STATIC_OBJECT_FIELD: usize = 145;
pub const IDX_GET_STATIC_LONG_FIELD: usize = 151;
pub const IDX_SET_STATIC_OBJECT_FIELD: usize = 154;
pub const IDX_NEW_STRING_UTF: usize = 167;
// Used by knox-client (which includes this file), not by knox-ferric itself.
#[allow(dead_code)]
pub const IDX_GET_STRING_UTF_CHARS: usize = 169;
#[allow(dead_code)]
pub const IDX_RELEASE_STRING_UTF_CHARS: usize = 170;
pub const IDX_GET_ARRAY_LENGTH: usize = 171;
pub const IDX_GET_OBJECT_ARRAY_ELEMENT: usize = 173;
pub const IDX_NEW_BYTE_ARRAY: usize = 176;
pub const IDX_NEW_INT_ARRAY: usize = 179;
pub const IDX_NEW_FLOAT_ARRAY: usize = 181;
pub const IDX_GET_BYTE_ARRAY_REGION: usize = 200;
pub const IDX_GET_INT_ARRAY_REGION: usize = 203;
pub const IDX_GET_FLOAT_ARRAY_REGION: usize = 205;
pub const IDX_SET_INT_ARRAY_REGION: usize = 211;
pub const IDX_EXCEPTION_CHECK: usize = 228;

/// A `JNIEnv*` of the current thread.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Env(*mut c_void);

impl Env {
    pub fn from_raw(env: *mut c_void) -> Option<Self> {
        (!env.is_null()).then_some(Self(env))
    }

    /// # Safety
    /// `F` must be the C type of the function at `idx` (an `extern "system" fn` pointer).
    unsafe fn f<F: Copy>(self, idx: usize) -> F {
        debug_assert_eq!(size_of::<F>(), size_of::<*const c_void>());
        // SAFETY: a `JNIEnv*` points at a pointer to the function table, which has 229+ entries.
        unsafe {
            let table = *(self.0 as *const *const *const c_void);
            let p = *table.add(idx);
            core::mem::transmute_copy::<*const c_void, F>(&p)
        }
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn find_class(self, name: &CStr) -> JObject {
        let f: extern "system" fn(*mut c_void, *const c_char) -> JObject = unsafe { self.f(IDX_FIND_CLASS) };
        f(self.0, name.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn exception_check(self) -> bool {
        let f: extern "system" fn(*mut c_void) -> u8 = unsafe { self.f(IDX_EXCEPTION_CHECK) };
        f(self.0) != 0
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn exception_clear(self) {
        let f: extern "system" fn(*mut c_void) = unsafe { self.f(IDX_EXCEPTION_CLEAR) };
        f(self.0)
    }

    /// The pending exception (a local reference), or null.
    ///
    /// # Safety
    /// See the module docs.
    pub unsafe fn exception_occurred(self) -> JObject {
        let f: extern "system" fn(*mut c_void) -> JObject = unsafe { self.f(IDX_EXCEPTION_OCCURRED) };
        f(self.0)
    }

    /// Makes `t` (a `Throwable`) the pending exception again.
    ///
    /// # Safety
    /// See the module docs; no exception may be pending.
    pub unsafe fn throw(self, t: JObject) -> i32 {
        let f: extern "system" fn(*mut c_void, JObject) -> i32 = unsafe { self.f(IDX_THROW) };
        f(self.0, t)
    }

    /// Clears a pending exception; true if there was one.
    ///
    /// # Safety
    /// See the module docs.
    pub unsafe fn take_exception(self) -> bool {
        let pending = unsafe { self.exception_check() };
        if pending {
            unsafe { self.exception_clear() };
        }
        pending
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_global_ref(self, o: JObject) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject) -> JObject = unsafe { self.f(IDX_NEW_GLOBAL_REF) };
        f(self.0, o)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn delete_global_ref(self, o: JObject) {
        if o.is_null() {
            return;
        }
        let f: extern "system" fn(*mut c_void, JObject) = unsafe { self.f(IDX_DELETE_GLOBAL_REF) };
        f(self.0, o)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn delete_local_ref(self, o: JObject) {
        if o.is_null() {
            return;
        }
        let f: extern "system" fn(*mut c_void, JObject) = unsafe { self.f(IDX_DELETE_LOCAL_REF) };
        f(self.0, o)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn is_same_object(self, a: JObject, b: JObject) -> bool {
        let f: extern "system" fn(*mut c_void, JObject, JObject) -> u8 = unsafe { self.f(IDX_IS_SAME_OBJECT) };
        f(self.0, a, b) != 0
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_local_ref(self, o: JObject) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject) -> JObject = unsafe { self.f(IDX_NEW_LOCAL_REF) };
        f(self.0, o)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_object(self, class: JObject, ctor: MethodId, args: &[JValue]) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> JObject =
            unsafe { self.f(IDX_NEW_OBJECT_A) };
        f(self.0, class, ctor, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn is_instance_of(self, o: JObject, class: JObject) -> bool {
        let f: extern "system" fn(*mut c_void, JObject, JObject) -> u8 = unsafe { self.f(IDX_IS_INSTANCE_OF) };
        f(self.0, o, class) != 0
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_method_id(self, class: JObject, name: &CStr, sig: &CStr) -> MethodId {
        let f: extern "system" fn(*mut c_void, JObject, *const c_char, *const c_char) -> MethodId =
            unsafe { self.f(IDX_GET_METHOD_ID) };
        f(self.0, class, name.as_ptr(), sig.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_static_method_id(self, class: JObject, name: &CStr, sig: &CStr) -> MethodId {
        let f: extern "system" fn(*mut c_void, JObject, *const c_char, *const c_char) -> MethodId =
            unsafe { self.f(IDX_GET_STATIC_METHOD_ID) };
        f(self.0, class, name.as_ptr(), sig.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_field_id(self, class: JObject, name: &CStr, sig: &CStr) -> FieldId {
        let f: extern "system" fn(*mut c_void, JObject, *const c_char, *const c_char) -> FieldId =
            unsafe { self.f(IDX_GET_FIELD_ID) };
        f(self.0, class, name.as_ptr(), sig.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_static_field_id(self, class: JObject, name: &CStr, sig: &CStr) -> FieldId {
        let f: extern "system" fn(*mut c_void, JObject, *const c_char, *const c_char) -> FieldId =
            unsafe { self.f(IDX_GET_STATIC_FIELD_ID) };
        f(self.0, class, name.as_ptr(), sig.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_object(self, o: JObject, m: MethodId, args: &[JValue]) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> JObject =
            unsafe { self.f(IDX_CALL_OBJECT_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_boolean(self, o: JObject, m: MethodId, args: &[JValue]) -> bool {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> u8 =
            unsafe { self.f(IDX_CALL_BOOLEAN_METHOD_A) };
        f(self.0, o, m, args.as_ptr()) != 0
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_short(self, o: JObject, m: MethodId, args: &[JValue]) -> i16 {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> i16 =
            unsafe { self.f(IDX_CALL_SHORT_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn set_short_field(self, o: JObject, fid: FieldId, v: i16) {
        let f: extern "system" fn(*mut c_void, JObject, FieldId, i16) = unsafe { self.f(IDX_SET_SHORT_FIELD) };
        f(self.0, o, fid, v)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn set_float_field(self, o: JObject, fid: FieldId, v: f32) {
        let f: extern "system" fn(*mut c_void, JObject, FieldId, f32) = unsafe { self.f(IDX_SET_FLOAT_FIELD) };
        f(self.0, o, fid, v)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_int(self, o: JObject, m: MethodId, args: &[JValue]) -> i32 {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> i32 =
            unsafe { self.f(IDX_CALL_INT_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_long(self, o: JObject, m: MethodId, args: &[JValue]) -> i64 {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> i64 =
            unsafe { self.f(IDX_CALL_LONG_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_float(self, o: JObject, m: MethodId, args: &[JValue]) -> f32 {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> f32 =
            unsafe { self.f(IDX_CALL_FLOAT_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn set_object_field(self, o: JObject, fid: FieldId, v: JObject) {
        let f: extern "system" fn(*mut c_void, JObject, FieldId, JObject) = unsafe { self.f(IDX_SET_OBJECT_FIELD) };
        f(self.0, o, fid, v)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_void(self, o: JObject, m: MethodId, args: &[JValue]) {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) =
            unsafe { self.f(IDX_CALL_VOID_METHOD_A) };
        f(self.0, o, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_static_object(self, class: JObject, m: MethodId, args: &[JValue]) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> JObject =
            unsafe { self.f(IDX_CALL_STATIC_OBJECT_METHOD_A) };
        f(self.0, class, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_object_field(self, o: JObject, fid: FieldId) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> JObject = unsafe { self.f(IDX_GET_OBJECT_FIELD) };
        f(self.0, o, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_byte_field(self, o: JObject, fid: FieldId) -> i8 {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> i8 = unsafe { self.f(IDX_GET_BYTE_FIELD) };
        f(self.0, o, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_int_field(self, o: JObject, fid: FieldId) -> i32 {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> i32 = unsafe { self.f(IDX_GET_INT_FIELD) };
        f(self.0, o, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_float_field(self, o: JObject, fid: FieldId) -> f32 {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> f32 = unsafe { self.f(IDX_GET_FLOAT_FIELD) };
        f(self.0, o, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_static_object_field(self, class: JObject, fid: FieldId) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> JObject =
            unsafe { self.f(IDX_GET_STATIC_OBJECT_FIELD) };
        f(self.0, class, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn get_static_long_field(self, class: JObject, fid: FieldId) -> i64 {
        let f: extern "system" fn(*mut c_void, JObject, FieldId) -> i64 = unsafe { self.f(IDX_GET_STATIC_LONG_FIELD) };
        f(self.0, class, fid)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn set_static_object_field(self, class: JObject, fid: FieldId, v: JObject) {
        let f: extern "system" fn(*mut c_void, JObject, FieldId, JObject) = unsafe { self.f(IDX_SET_STATIC_OBJECT_FIELD) };
        f(self.0, class, fid, v)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_string_utf(self, s: &CStr) -> JObject {
        let f: extern "system" fn(*mut c_void, *const c_char) -> JObject = unsafe { self.f(IDX_NEW_STRING_UTF) };
        f(self.0, s.as_ptr())
    }

    /// A Java string's text (lossy UTF-8), or `None` for null.
    ///
    /// # Safety
    /// See the module docs; `s` is a live `java.lang.String` reference or null.
    #[allow(dead_code)] // knox-client's, not knox-ferric's
    pub unsafe fn string_utf(self, s: JObject) -> Option<String> {
        if s.is_null() {
            return None;
        }
        let get: extern "system" fn(*mut c_void, JObject, *mut u8) -> *const c_char = unsafe { self.f(IDX_GET_STRING_UTF_CHARS) };
        let release: extern "system" fn(*mut c_void, JObject, *const c_char) = unsafe { self.f(IDX_RELEASE_STRING_UTF_CHARS) };
        let p = get(self.0, s, core::ptr::null_mut());
        if p.is_null() {
            return None;
        }
        // SAFETY: GetStringUTFChars returns a NUL-terminated buffer, valid until released.
        let text = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        release(self.0, s, p);
        Some(text)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn array_length(self, a: JObject) -> i32 {
        let f: extern "system" fn(*mut c_void, JObject) -> i32 = unsafe { self.f(IDX_GET_ARRAY_LENGTH) };
        f(self.0, a)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn array_element(self, a: JObject, i: i32) -> JObject {
        let f: extern "system" fn(*mut c_void, JObject, i32) -> JObject = unsafe { self.f(IDX_GET_OBJECT_ARRAY_ELEMENT) };
        f(self.0, a, i)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn set_int_field(self, o: JObject, fid: FieldId, v: i32) {
        let f: extern "system" fn(*mut c_void, JObject, FieldId, i32) = unsafe { self.f(IDX_SET_INT_FIELD) };
        f(self.0, o, fid, v)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_static_void(self, class: JObject, m: MethodId, args: &[JValue]) {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) =
            unsafe { self.f(IDX_CALL_STATIC_VOID_METHOD_A) };
        f(self.0, class, m, args.as_ptr())
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn call_static_int(self, class: JObject, m: MethodId, args: &[JValue]) -> i32 {
        let f: extern "system" fn(*mut c_void, JObject, MethodId, *const JValue) -> i32 =
            unsafe { self.f(IDX_CALL_STATIC_INT_METHOD_A) };
        f(self.0, class, m, args.as_ptr())
    }

    /// `NewByteArray` (null with an exception pending if out of memory).
    ///
    /// # Safety
    /// See the module docs.
    pub unsafe fn new_byte_array(self, len: i32) -> JObject {
        let f: extern "system" fn(*mut c_void, i32) -> JObject = unsafe { self.f(IDX_NEW_BYTE_ARRAY) };
        f(self.0, len)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_int_array(self, len: i32) -> JObject {
        let f: extern "system" fn(*mut c_void, i32) -> JObject = unsafe { self.f(IDX_NEW_INT_ARRAY) };
        f(self.0, len)
    }

    /// # Safety
    /// See the module docs.
    pub unsafe fn new_float_array(self, len: i32) -> JObject {
        let f: extern "system" fn(*mut c_void, i32) -> JObject = unsafe { self.f(IDX_NEW_FLOAT_ARRAY) };
        f(self.0, len)
    }

    /// Copies `out.len()` elements of the `byte[]` `a`, from index `start`.
    ///
    /// # Safety
    /// See the module docs; `start + out.len()` must not exceed the array's length.
    pub unsafe fn get_byte_array_region(self, a: JObject, start: i32, out: &mut [i8]) {
        let f: extern "system" fn(*mut c_void, JObject, i32, i32, *mut i8) = unsafe { self.f(IDX_GET_BYTE_ARRAY_REGION) };
        f(self.0, a, start, out.len() as i32, out.as_mut_ptr())
    }

    /// Copies `out.len()` elements of the `float[]` `a`, from index `start`.
    ///
    /// # Safety
    /// See the module docs; `start + out.len()` must not exceed the array's length.
    pub unsafe fn get_float_array_region(self, a: JObject, start: i32, out: &mut [f32]) {
        let f: extern "system" fn(*mut c_void, JObject, i32, i32, *mut f32) =
            unsafe { self.f(IDX_GET_FLOAT_ARRAY_REGION) };
        f(self.0, a, start, out.len() as i32, out.as_mut_ptr())
    }

    /// Copies `out.len()` elements of the `int[]` `a`, from index `start`.
    ///
    /// # Safety
    /// See the module docs; `start + out.len()` must not exceed the array's length.
    pub unsafe fn get_int_array_region(self, a: JObject, start: i32, out: &mut [i32]) {
        let f: extern "system" fn(*mut c_void, JObject, i32, i32, *mut i32) = unsafe { self.f(IDX_GET_INT_ARRAY_REGION) };
        f(self.0, a, start, out.len() as i32, out.as_mut_ptr())
    }

    /// Writes `v` into the `int[]` `a` from index `start`.
    ///
    /// # Safety
    /// See the module docs; `start + v.len()` must not exceed the array's length.
    pub unsafe fn set_int_array_region(self, a: JObject, start: i32, v: &[i32]) {
        let f: extern "system" fn(*mut c_void, JObject, i32, i32, *const i32) = unsafe { self.f(IDX_SET_INT_ARRAY_REGION) };
        f(self.0, a, start, v.len() as i32, v.as_ptr())
    }

    /// `ClassLoader.getSystemClassLoader().loadClass(name)` as a global reference (null on
    /// failure, with the exception cleared). The game's classes are on the application class
    /// path, which `FindClass` from a hook may not search.
    ///
    /// # Safety
    /// See the module docs.
    pub unsafe fn load_class(self, dotted_name: &CStr) -> JObject {
        unsafe {
            let cl = self.find_class(c"java/lang/ClassLoader");
            if cl.is_null() {
                self.take_exception();
                return core::ptr::null_mut();
            }
            let get = self.get_static_method_id(cl, c"getSystemClassLoader", c"()Ljava/lang/ClassLoader;");
            let load = self.get_method_id(cl, c"loadClass", c"(Ljava/lang/String;)Ljava/lang/Class;");
            if get.is_null() || load.is_null() || self.take_exception() {
                self.delete_local_ref(cl);
                return core::ptr::null_mut();
            }
            let loader = self.call_static_object(cl, get, &[]);
            let name = if self.take_exception() { core::ptr::null_mut() } else { self.new_string_utf(dotted_name) };
            let mut out = core::ptr::null_mut();
            if !loader.is_null() && !name.is_null() && !self.take_exception() {
                let local = self.call_object(loader, load, &[JValue { l: name }]);
                if !self.take_exception() && !local.is_null() {
                    out = self.new_global_ref(local);
                }
                self.delete_local_ref(local);
            }
            self.take_exception();
            self.delete_local_ref(name);
            self.delete_local_ref(loader);
            self.delete_local_ref(cl);
            out
        }
    }
}
