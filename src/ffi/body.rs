//! `chttp_get_body`：将原始字节复制到调用方缓冲区，并消费租约。

use std::os::raw::c_char;
use std::sync::atomic::Ordering;

use crate::error::{
    CHTTP_ERR_BUFFER_TOO_SMALL, CHTTP_ERR_INVALID_ARG, CHTTP_NF_CONSUMED, CHTTP_OK, Reason,
};
use crate::ffi::check;
use crate::handle::chttp_handle;

pub unsafe fn get_body(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    body_buf: *mut u8,
    body_buf_len: usize,
    out_body_len: *mut usize,
    out_notfound_reason: *mut i32,
) -> i32 {
    if handle.is_null() || request_id.is_null() || out_body_len.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    unsafe { *out_body_len = 0 };
    if !out_notfound_reason.is_null() {
        unsafe { *out_notfound_reason = 0 };
    }

    let id = match unsafe { check::text(request_id) } {
        Some(id) if !id.is_empty() && id.len() <= 63 => id,
        _ => return CHTTP_ERR_INVALID_ARG,
    };
    if check::null_buf_with_len(body_buf, body_buf_len) {
        return CHTTP_ERR_INVALID_ARG;
    }

    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    let payload = match inner.leases.get(id) {
        Some(entry) => entry.payload.clone(),
        None => return super::not_found(&inner, id, out_notfound_reason),
    };
    let need = payload.body.len();

    // 空 `body` 统一了探测与真实读取：始终成功，且始终消费。
    if need == 0 {
        let entry = match inner.leases.get(id) {
            Some(entry) => entry,
            None => return super::not_found(&inner, id, out_notfound_reason),
        };
        if entry
            .consumed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return super::not_found_code(CHTTP_NF_CONSUMED, out_notfound_reason);
        }
        let signal = entry.signal.clone();
        drop(entry);

        inner.leases.remove(id);
        signal.set_consumed();
        inner.record_reason(id, Reason::Consumed);
        unsafe { *out_body_len = 0 };
        return CHTTP_OK;
    }

    // 探测和过短的缓冲区绝不会消费租约，可以重试。
    if body_buf.is_null() || body_buf_len < need {
        unsafe { *out_body_len = need };
        return CHTTP_ERR_BUFFER_TOO_SMALL;
    }

    let entry = match inner.leases.get(id) {
        Some(entry) => entry,
        None => return super::not_found(&inner, id, out_notfound_reason),
    };
    if entry
        .consumed
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return super::not_found_code(CHTTP_NF_CONSUMED, out_notfound_reason);
    }
    let signal = entry.signal.clone();
    drop(entry);

    unsafe { std::ptr::copy_nonoverlapping(payload.body.as_ptr(), body_buf, need) };

    inner.leases.remove(id);
    signal.set_consumed();
    inner.record_reason(id, Reason::Consumed);
    unsafe { *out_body_len = need };
    CHTTP_OK
}
