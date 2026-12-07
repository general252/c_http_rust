//! `chttp_get_meta`: idempotent, cached metadata read.

use std::os::raw::c_char;

use crate::error::{CHTTP_ERR_BUFFER_TOO_SMALL, CHTTP_ERR_INVALID_ARG, CHTTP_OK};
use crate::ffi::check;
use crate::handle::chttp_handle;

pub unsafe fn get_meta(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    json_buf: *mut c_char,
    json_buf_len: usize,
    out_json_len: *mut usize,
    out_notfound_reason: *mut i32,
) -> i32 {
    if handle.is_null() || request_id.is_null() || out_json_len.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    unsafe { *out_json_len = 0 };
    if !out_notfound_reason.is_null() {
        unsafe { *out_notfound_reason = 0 };
    }

    let id = match unsafe { check::text(request_id) } {
        Some(id) if !id.is_empty() && id.len() <= 63 => id,
        _ => return CHTTP_ERR_INVALID_ARG,
    };
    if check::null_buf_with_len(json_buf.cast::<u8>(), json_buf_len) {
        return CHTTP_ERR_INVALID_ARG;
    }

    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    // `get_meta` is idempotent and never consumes the lease.
    let payload = match inner.leases.get(id) {
        Some(entry) => entry.payload.clone(),
        None => return super::not_found(&inner, id, out_notfound_reason),
    };

    let json = payload.meta_json();
    let need = json.len();

    // Probe mode (NULL, 0) and a too-small buffer both report the same need.
    if json_buf.is_null() || json_buf_len < need + 1 {
        unsafe { *out_json_len = need };
        return CHTTP_ERR_BUFFER_TOO_SMALL;
    }

    match unsafe { check::write_cstr(json_buf, json_buf_len, json) } {
        Ok(()) => {
            unsafe { *out_json_len = need };
            CHTTP_OK
        }
        Err(need) => {
            unsafe { *out_json_len = need };
            CHTTP_ERR_BUFFER_TOO_SMALL
        }
    }
}
