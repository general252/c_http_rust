//! `chttp_send_reply`: validate the reply JSON and hand it to the handler.

use std::os::raw::c_char;

use crate::error::{CHTTP_ERR_INVALID_ARG, CHTTP_NF_CLIENT_GONE, CHTTP_OK, Reason};
use crate::ffi::check;
use crate::handle::chttp_handle;
use crate::pending::ReplyMsg;

pub unsafe fn send_reply(
    handle: *mut chttp_handle,
    request_id: *const c_char,
    reply_json: *const c_char,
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

    // A reply for an id that is not waiting is a normal business outcome.
    if !inner.pending.contains_key(id) {
        return super::not_found(&inner, id, out_notfound_reason);
    }

    let parsed = if reply_json.is_null() {
        Err("reply_json is null".to_string())
    } else {
        match unsafe { check::text(reply_json) } {
            Some(text) => crate::reply_json::parse(text, &inner.config),
            None => Err("reply_json is not valid UTF-8".to_string()),
        }
    };

    let data = match parsed {
        Ok(data) => data,
        Err(error) => {
            // Invalid arguments do not consume the waiting entry, but three
            // consecutive failures terminate the request with 500 bad_reply.
            let count = match inner.pending.get(id) {
                Some(entry) => entry.bump_bad_reply(),
                None => 0,
            };
            tracing::warn!(request_id = %id, %error, count, "invalid reply json");

            if count >= 3 {
                if let Some((_, pending)) = inner.pending.remove(id) {
                    pending.send(ReplyMsg::BadReply);
                }
                inner.leases.remove(id);
                inner.record_reason(id, Reason::Finalized);
                inner.ids.remove(id);
            }
            return CHTTP_ERR_INVALID_ARG;
        }
    };

    let entry = match inner.pending.remove(id) {
        Some((_, entry)) => entry,
        None => return super::not_found(&inner, id, out_notfound_reason),
    };

    if !entry.send(ReplyMsg::Reply(data)) {
        // The handler future is gone: client disconnected or shutdown.
        inner.leases.remove(id);
        inner.record_reason(id, Reason::ClientGone);
        inner.ids.remove(id);
        return super::not_found_code(CHTTP_NF_CLIENT_GONE, out_notfound_reason);
    }

    // Replying releases the lease immediately instead of waiting for timeout.
    inner.leases.remove(id);
    inner.record_reason(id, Reason::Finalized);
    inner.ids.remove(id);

    tracing::debug!(request_id = %id, "reply accepted");
    CHTTP_OK
}
