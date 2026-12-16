#![allow(
    unknown_lints,
    non_upper_case_globals,
    dead_code,
    non_camel_case_types,
    improper_ctypes,
    non_snake_case,
    clippy::all
)]
#[cfg(not(feature = "docs-rs"))]
include!(concat!(env!("OUT_DIR"), "/c4_header.rs"));

#[cfg(feature = "docs-rs")]
include!("c4_header_for_docs.rs");

// LiteCore and Fleece define these as `static inline` functions, so bindgen cannot link
// directly to them. Its `wrap_static_fns` option would generate out-of-line C
// shims, adding an FFI call and a C compilation step. Keeping these small
// implementations in Rust lets the Rust wrappers be inlined by downstream code.

#[inline]
#[allow(non_snake_case)]
pub unsafe fn c4SliceEqual(a: C4Slice, b: C4Slice) -> bool {
    FLSlice_Equal(a, b)
}

#[inline]
pub unsafe fn c4slice_free(s: C4SliceResult) {
    FLSliceResult_Release(s)
}

#[inline]
pub unsafe fn c4cert_retain(cert: *mut C4Cert) -> *mut C4Cert {
    c4base_retain(cert as *mut std::os::raw::c_void) as *mut C4Cert
}

#[inline]
pub unsafe fn c4coll_retain(collection: *mut C4Collection) -> *mut C4Collection {
    c4base_retain(collection as *mut std::os::raw::c_void) as *mut C4Collection
}

#[inline]
pub unsafe fn c4db_retain(db: *mut C4Database) -> *mut C4Database {
    c4base_retain(db as *mut std::os::raw::c_void) as *mut C4Database
}

#[inline]
pub unsafe fn c4index_retain(index: *mut C4Index) -> *mut C4Index {
    c4base_retain(index as *mut std::os::raw::c_void) as *mut C4Index
}

#[inline]
pub unsafe fn c4indexupdater_retain(updater: *mut C4IndexUpdater) -> *mut C4IndexUpdater {
    c4base_retain(updater as *mut std::os::raw::c_void) as *mut C4IndexUpdater
}

#[inline]
pub unsafe fn c4keypair_retain(keypair: *mut C4KeyPair) -> *mut C4KeyPair {
    c4base_retain(keypair as *mut std::os::raw::c_void) as *mut C4KeyPair
}

#[inline]
pub unsafe fn c4query_retain(query: *mut C4Query) -> *mut C4Query {
    c4base_retain(query as *mut std::os::raw::c_void) as *mut C4Query
}

#[inline]
pub unsafe fn c4cert_release(cert: *mut C4Cert) {
    c4base_release(cert as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4coll_release(collection: *mut C4Collection) {
    c4base_release(collection as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4db_release(db: *mut C4Database) {
    c4base_release(db as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4index_release(index: *mut C4Index) {
    c4base_release(index as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4indexupdater_release(updater: *mut C4IndexUpdater) {
    c4base_release(updater as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4keypair_release(keypair: *mut C4KeyPair) {
    c4base_release(keypair as *mut std::os::raw::c_void)
}

#[inline]
#[allow(non_snake_case)]
pub unsafe fn FLSliceResult_Release(s: FLSliceResult) {
    _FLBuf_Release(s.buf);
    std::mem::forget(s);
}

#[inline]
#[allow(non_snake_case)]
pub unsafe fn FLArray_Release(a: FLArray) {
    FLValue_Release(a as *const _FLValue);
}

#[inline]
#[allow(non_snake_case)]
pub unsafe fn FLMutableDict_Release(d: FLMutableDict) {
    FLValue_Release(d as *const _FLValue);
}

#[inline]
#[allow(non_snake_case)]
pub unsafe fn FLMutableDict_SetInt(d: FLMutableDict, key: FLString, val: i64) {
    FLSlot_SetInt(FLMutableDict_Set(d, key), val);
}

#[inline]
#[allow(non_snake_case)]
pub unsafe fn FLMutableDict_SetString(d: FLMutableDict, key: FLString, val: FLString) {
    FLSlot_SetString(FLMutableDict_Set(d, key), val);
}

#[inline]
pub unsafe fn c4query_release(r: *mut C4Query) {
    c4base_release(r as *mut std::os::raw::c_void)
}

#[inline]
pub unsafe fn c4queryenum_restart(e: *mut C4QueryEnumerator, out_error: *mut C4Error) -> bool {
    c4queryenum_seek(e, -1, out_error)
}
