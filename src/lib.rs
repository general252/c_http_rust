//! chttp — 一个供 C 调用的 HTTP 请求代理库。
//!
//! Rust（axum/hyper + tokio）接收并解析 HTTP 请求，并通过阻塞式 poll/get/reply 协议将它们交给
//! C 侧。没有任何所有权跨越 FFI 边界，库返回的任何指针都不得由 C 释放。
//!
//! 每个导出函数都将整个函数体包裹在 `catch_unwind` 中，因为自 Rust 1.81 起，
//! 逃逸出 `extern "C"` 的 panic 会终止宿主进程。

#![allow(non_camel_case_types)]
// 每个入口点的指针/生命周期义务已在 `chttp.h` 中统一说明；
// 在每个函数上重复 `# Safety` 小节只会造成重复。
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

/// 执行 FFI 函数体，将任何 panic 转换为 `CHTTP_ERR_PANIC`。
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

// ======================= 生命周期 =======================

/// 根据 JSON 配置字符串创建实例（DESIGN §8.3）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_init(
    config_json: *const c_char,
    out_handle: *mut *mut chttp_handle,
) -> i32 {
    guarded(|| unsafe { ffi::init::init(config_json, out_handle) })
}

/// 关闭并释放实例。`NULL` 表示空操作。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_free(handle: *mut chttp_handle) {
    if catch_unwind(AssertUnwindSafe(|| unsafe { ffi::init::free(handle) })).is_err() {
        eprintln!("chttp: panic while freeing the handle");
    }
}

/// 将实际监听地址复制到 `buf` 中。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_local_addr(
    handle: *mut chttp_handle,
    buf: *mut c_char,
    buf_len: usize,
) -> i32 {
    guarded(|| unsafe { ffi::init::local_addr(handle, buf, buf_len) })
}

// ======================= 请求处理 =======================

/// 从队列中取出一个请求，返回其 id 和 `body` 长度。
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

/// 读取请求元数据 JSON（幂等，不会消耗租约）。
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

/// 复制 `raw` `body` 字节；成功调用会消耗租约。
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

/// 放弃一个已租用的请求；处理器返回 503 `request_abandoned`。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn chttp_discard_request(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    out_notfound_reason: *mut i32,
) -> i32 {
    guarded(|| unsafe { ffi::discard::discard(handle, request_id, out_notfound_reason) })
}

/// 使用 JSON 文档回复（DESIGN §8.2）。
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
