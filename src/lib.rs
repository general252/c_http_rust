//! chttp — an HTTP request proxy library meant to be called from C.
//!
//! Rust (axum/hyper + tokio) receives and parses HTTP requests and hands them to
//! the C side through a blocking poll/get/reply protocol. No ownership crosses
//! the FFI boundary and no pointer returned by the library may be freed by C.
//!
//! Every exported function wraps its whole body in `catch_unwind`, because since
//! Rust 1.81 a panic escaping `extern "C"` aborts the host process.

#![allow(non_camel_case_types)]
// The pointer/lifetime obligations of every entry point are documented once in
// `chttp.h`; repeating a `# Safety` section per function would just duplicate it.
#![allow(clippy::missing_safety_doc)]

mod error;
pub mod ffi;
mod handle;
mod json;
mod lease;
mod lease_signal;
mod payload;
mod pending;
mod queue;
mod reply_json;
mod server;
mod tunnel;

use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::error::CHTTP_ERR_PANIC;
pub use crate::handle::chttp_handle;

/// Run an FFI body, turning any panic into `CHTTP_ERR_PANIC`.
fn guarded<F: FnOnce() -> i32>(body: F) -> i32 {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(code) => code,
        Err(_) => {
            eprintln!("chttp: panic caught at the FFI boundary");
            tracing::error!("panic caught at the FFI boundary");
            CHTTP_ERR_PANIC
        }
    }
}

// ======================= lifecycle =======================

/// Create an instance from a JSON configuration string (DESIGN §8.3).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_init(
    config_json: *const c_char,
    out_handle: *mut *mut chttp_handle,
) -> i32 {
    guarded(|| unsafe { ffi::init::init(config_json, out_handle) })
}

/// Shut down and release an instance. `NULL` is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_free(handle: *mut chttp_handle) {
    if catch_unwind(AssertUnwindSafe(|| unsafe { ffi::init::free(handle) })).is_err() {
        eprintln!("chttp: panic while freeing the handle");
    }
}

/// Copy the actual listening address into `buf`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_local_addr(
    handle: *mut chttp_handle,
    buf: *mut c_char,
    buf_len: usize,
) -> i32 {
    guarded(|| unsafe { ffi::init::local_addr(handle, buf, buf_len) })
}

// ======================= request processing =======================

/// Take one request out of the queue, returning its id and body length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_poll_request(
    handle: *mut chttp_handle,
    timeout_ms: u64,
    request_id_buf: *mut c_char,
    request_id_buf_len: usize,
    out_body_len: *mut u64,
) -> i32 {
    guarded(|| unsafe {
        ffi::poll::poll(
            handle,
            timeout_ms,
            request_id_buf,
            request_id_buf_len,
            out_body_len,
        )
    })
}

/// Read the request metadata JSON (idempotent, does not consume the lease).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_get_meta(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    json_buf: *mut c_char,
    json_buf_len: usize,
    out_json_len: *mut usize,
    out_notfound_reason: *mut i32,
) -> i32 {
    guarded(|| unsafe {
        ffi::meta::get_meta(
            handle,
            request_id,
            json_buf,
            json_buf_len,
            out_json_len,
            out_notfound_reason,
        )
    })
}

/// Copy the raw body bytes out; a successful call consumes the lease.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_get_body(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    body_buf: *mut u8,
    body_buf_len: usize,
    out_body_len: *mut usize,
    out_notfound_reason: *mut i32,
) -> i32 {
    guarded(|| unsafe {
        ffi::body::get_body(
            handle,
            request_id,
            body_buf,
            body_buf_len,
            out_body_len,
            out_notfound_reason,
        )
    })
}

/// Abandon a leased request; the handler answers 503 `request_abandoned`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_discard_request(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    out_notfound_reason: *mut i32,
) -> i32 {
    guarded(|| unsafe { ffi::discard::discard(handle, request_id, out_notfound_reason) })
}

/// Reply with a JSON document (DESIGN §8.2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_send_reply(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    reply_json: *const c_char,
    out_notfound_reason: *mut i32,
) -> i32 {
    guarded(|| unsafe {
        ffi::reply::send_reply(handle, request_id, reply_json, out_notfound_reason)
    })
}
