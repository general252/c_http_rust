//! `chttp_discard_request`: give up a leased request, the handler answers 503.

use std::os::raw::c_char;

use crate::error::{CHTTP_ERR_INVALID_ARG, CHTTP_OK, Reason};
use crate::ffi::check;
use crate::handle::chttp_handle;
use crate::pending::ReplyMsg;

pub unsafe fn discard(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    out_notfound_reason: *mut i32,
) -> i32 {
    if handle.is_null() || request_id.is_null() {
        return CHTTP_ERR_INVALID_ARG;
    }
    if !out_notfound_reason.is_null() {
        unsafe { *out_notfound_reason = 0 };
    }

    let id = match unsafe { check::text(request_id) } {
        Some(id) if !id.is_empty() && id.len() <= 63 => id,
        _ => return CHTTP_ERR_INVALID_ARG,
    };

    let inner = unsafe { &*handle }.inner.clone();
    let _guard = inner.gate.read();

    let removed = inner.leases.remove(id);
    let entry = match removed {
        Some((_, entry)) => entry,
        // Already consumed by get_body, already replied, expired or unknown.
        None => return super::not_found(&inner, id, out_notfound_reason),
    };

    // Stop the lease timer and wake the handler with "abandoned".
    entry.signal.set_consumed();
    inner.record_reason(id, Reason::Consumed);
    if let Some((_, pending)) = inner.pending.remove(id) {
        pending.send(ReplyMsg::Abandoned);
    }
    inner.ids.remove(id);

    tracing::debug!(request_id = %id, "request discarded");
    CHTTP_OK
}
