//! `chttp_poll_request`.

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

/// Minimum caller buffer size guaranteed to hold any request id plus NUL.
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
        // Do not consume anything on an invalid buffer.
        return CHTTP_ERR_INVALID_ARG;
    }
    unsafe { *out_body_len = 0 };

    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    // `0` is non-blocking, `u64::MAX` waits forever, anything else is a
    // millisecond budget measured with a monotonic clock.
    let deadline = if timeout_ms == u64::MAX {
        None
    } else {
        // An overflowing deadline behaves like an infinite wait.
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
            // Drop the item instead of leasing it; the handler is being woken
            // by the shutdown broadcast.
            inner.pending.remove(&item.id);
            inner.record_reason(&item.id, Reason::Finalized);
            inner.ids.remove(&item.id);
            return CHTTP_ERR_SHUTDOWN;
        }

        let now = Instant::now();
        if item.payload.deadline <= now {
            // The request already timed out before anyone could lease it.
            inner.pending.remove(&item.id);
            inner.record_reason(&item.id, Reason::RequestTimeout);
            inner.ids.remove(&item.id);
            continue;
        }

        // The handler can disappear before the request is polled (client went
        // away). Never lease an orphaned request.
        if !inner.pending.contains_key(&item.id) {
            inner.record_reason_if_absent(&item.id, Reason::ClientGone);
            inner.ids.remove(&item.id);
            continue;
        }

        // The lease never outlives the request deadline.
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
        // Wake the handler's lease timer with the effective deadline.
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
                // Cannot happen with the validated 65 byte minimum.
                inner.leases.remove(&item.id);
                inner.pending.remove(&item.id);
                inner.record_reason(&item.id, Reason::Finalized);
                inner.ids.remove(&item.id);
                return CHTTP_ERR_INVALID_ARG;
            }
        }
    }
}
