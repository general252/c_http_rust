//! FFI entry points, one module per exported function group.

pub mod body;
pub mod check;
pub mod config_json;
pub mod discard;
pub mod init;
pub mod meta;
pub mod poll;
pub mod reply;

use crate::error::{CHTTP_ERR_NOT_FOUND, CHTTP_ERR_SHUTDOWN, CHTTP_NF_NOT_POLLED};
use crate::handle::Inner;

/// Report `NOT_FOUND` with the best known reason. On a closing handle an id
/// that was never seen reports `SHUTDOWN` instead.
pub(crate) fn not_found(inner: &Inner, id: &str, out_reason: *mut i32) -> i32 {
    let code = match inner.reasons.get(id) {
        Some(record) => record.reason.code(),
        None => {
            if inner.is_closing() {
                return CHTTP_ERR_SHUTDOWN;
            }
            CHTTP_NF_NOT_POLLED
        }
    };
    if !out_reason.is_null() {
        unsafe { *out_reason = code };
    }
    CHTTP_ERR_NOT_FOUND
}

/// Report `NOT_FOUND` with a caller supplied reason code.
pub(crate) fn not_found_code(code: i32, out_reason: *mut i32) -> i32 {
    if !out_reason.is_null() {
        unsafe { *out_reason = code };
    }
    CHTTP_ERR_NOT_FOUND
}
