//! `chttp_poll_request` 的实现。

use std::os::raw::c_char;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, TryRecvError};

use crate::error::{
    CHTTP_ERR_INVALID_ARG, CHTTP_ERR_SHUTDOWN, CHTTP_ERR_TIMEOUT, CHTTP_OK, Reason,
};
use crate::ffi::check;
use crate::handle::chttp_handle;
use crate::lease::LeaseEntry;

/// 调用方缓冲区的最小尺寸，保证可容纳任意请求 `id` 加 NUL。
const ID_BUFFER_MIN: usize = 65;

pub unsafe fn poll(
    handle: *mut chttp_handle,
    timeout_ms: u64,
    request_id_buf: *mut c_char,
    request_id_buf_len: usize,
    out_body_len: *mut u64,
) -> i32 {
    if handle.is_null() || request_id_buf.is_null() || out_body_len.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    if request_id_buf_len < ID_BUFFER_MIN {
        // 缓冲区无效时不消费任何内容。
        return CHTTP_ERR_INVALID_ARG;
    }
    unsafe { *out_body_len = 0 };

    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    // `0` 表示非阻塞，`u64::MAX` 表示永久等待，其他值是以单调时钟
    // 计量的毫秒预算。
    let deadline = if timeout_ms == u64::MAX {
        None
    } else {
        // 溢出的截止时间按无限等待处理。
        Instant::now().checked_add(Duration::from_millis(timeout_ms))
    };

    loop {
        if inner.is_closing() {
            return CHTTP_ERR_SHUTDOWN;
        }

        let item = if timeout_ms == 0 {
            match inner.queue_rx.try_recv() {
                Ok(item) => item,
                Err(TryRecvError::Empty) => return CHTTP_ERR_TIMEOUT,
                Err(TryRecvError::Disconnected) => return CHTTP_ERR_SHUTDOWN,
            }
        } else {
            let slice = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return CHTTP_ERR_TIMEOUT;
                    }
                    remaining.min(Duration::from_millis(50))
                }
                None => Duration::from_millis(50),
            };
            match inner.queue_rx.recv_timeout(slice) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return CHTTP_ERR_TIMEOUT;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return CHTTP_ERR_SHUTDOWN,
            }
        };

        if inner.is_closing() {
            // 直接丢弃该条目而不建立租约；处理器正由
            // 关停广播唤醒。
            inner.pending.remove(&item.id);
            inner.record_reason(&item.id, Reason::Finalized);
            inner.ids.remove(&item.id);
            return CHTTP_ERR_SHUTDOWN;
        }

        let now = Instant::now();
        if item.payload.deadline <= now {
            // 在任何人能够建立租约之前，请求就已超时。
            inner.pending.remove(&item.id);
            inner.record_reason(&item.id, Reason::RequestTimeout);
            inner.ids.remove(&item.id);
            continue;
        }

        // 处理器可能在请求被轮询之前消失（客户端已
        // 离开）。绝不为孤立请求建立租约。
        if !inner.pending.contains_key(&item.id) {
            inner.record_reason_if_absent(&item.id, Reason::ClientGone);
            inner.ids.remove(&item.id);
            continue;
        }

        // 租约的存活时间绝不超过请求的截止时间。
        let lease_deadline = (now + inner.config.lease_timeout()).min(item.payload.deadline);
        inner.leases.insert(
            item.id.clone(),
            LeaseEntry {
                payload: item.payload.clone(),
                consumed: AtomicBool::new(false),
                signal: item.signal.clone(),
                deadline: lease_deadline,
            },
        );
        // 以有效截止时间唤醒处理器的租约定时器。
        item.signal.set_deadline(lease_deadline);

        let body_len = item.payload.body.len() as u64;
        match unsafe { check::write_cstr(request_id_buf, request_id_buf_len, &item.id) } {
            Ok(()) => {
                unsafe { *out_body_len = body_len };
                tracing::debug!(
                    request_id = %item.id,
                    body_len,
                    "request polled"
                );
                return CHTTP_OK;
            }
            Err(_) => {
                // 在已校验的 65 字节最小值下不可能发生。
                inner.leases.remove(&item.id);
                inner.pending.remove(&item.id);
                inner.record_reason(&item.id, Reason::Finalized);
                inner.ids.remove(&item.id);
                return CHTTP_ERR_INVALID_ARG;
            }
        }
    }
}
