//! FFI 入口点，每个导出函数组对应一个模块。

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

/// 以已知的最佳原因报告 `NOT_FOUND`。在正在关闭的句柄上，
/// 从未出现过的 `id` 会改为报告 `SHUTDOWN`。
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

/// 使用调用方提供的原因码报告 `NOT_FOUND`。
pub(crate) fn not_found_code(code: i32, out_reason: *mut i32) -> i32 {
    if !out_reason.is_null() {
        unsafe { *out_reason = code };
    }
    CHTTP_ERR_NOT_FOUND
}
