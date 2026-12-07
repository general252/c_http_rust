//! C ABI status codes, `NOT_FOUND` detail reasons and their mapping.

/// Success.
pub const CHTTP_OK: i32 = 0;
/// Null pointer, illegal length, invalid JSON or a field with a wrong type / range.
pub const CHTTP_ERR_INVALID_ARG: i32 = -1;
/// Bind or runtime creation failed.
pub const CHTTP_ERR_INIT_FAILED: i32 = -2;
/// Unknown / already consumed / expired / disconnected request id.
pub const CHTTP_ERR_NOT_FOUND: i32 = -3;
/// The handle is shutting down or already closed.
pub const CHTTP_ERR_SHUTDOWN: i32 = -4;
/// A Rust panic was caught at the FFI boundary.
pub const CHTTP_ERR_PANIC: i32 = -5;
/// Unclassified internal library error.
#[allow(dead_code)] // part of the ABI even if the current implementation never emits it
pub const CHTTP_ERR_INTERNAL: i32 = -6;
/// Poll timed out without a request.
pub const CHTTP_ERR_TIMEOUT: i32 = -7;
/// Output buffer too small, required size written to the out parameter.
pub const CHTTP_ERR_BUFFER_TOO_SMALL: i32 = -8;

/// `NOT_FOUND` reason: unknown.
#[allow(dead_code)] // part of the ABI even if the current implementation never emits it
pub const CHTTP_NF_UNKNOWN: i32 = 0;
/// `NOT_FOUND` reason: the id was never delivered by `poll`.
pub const CHTTP_NF_NOT_POLLED: i32 = 1;
/// `NOT_FOUND` reason: the lease was already consumed (`get_body` / `discard`).
pub const CHTTP_NF_CONSUMED: i32 = 2;
/// `NOT_FOUND` reason: the pending entry was consumed (`send_reply` / `discard`).
pub const CHTTP_NF_FINALIZED: i32 = 3;
/// `NOT_FOUND` reason: the lease expired before `get_body`.
pub const CHTTP_NF_LEASE_EXPIRED: i32 = 4;
/// `NOT_FOUND` reason: the whole request timed out.
pub const CHTTP_NF_REQUEST_TIMEOUT: i32 = 5;
/// `NOT_FOUND` reason: the HTTP client went away.
pub const CHTTP_NF_CLIENT_GONE: i32 = 6;

/// Terminal states of a request, kept around briefly so that FFI calls made
/// after the fact can report a precise `NOT_FOUND` reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NotPolled,
    Consumed,
    Finalized,
    LeaseExpired,
    RequestTimeout,
    ClientGone,
}

impl Reason {
    /// Map to the `CHTTP_NF_*` value written to `out_notfound_reason`.
    pub fn code(self) -> i32 {
        match self {
            Reason::NotPolled => CHTTP_NF_NOT_POLLED,
            Reason::Consumed => CHTTP_NF_CONSUMED,
            Reason::Finalized => CHTTP_NF_FINALIZED,
            Reason::LeaseExpired => CHTTP_NF_LEASE_EXPIRED,
            Reason::RequestTimeout => CHTTP_NF_REQUEST_TIMEOUT,
            Reason::ClientGone => CHTTP_NF_CLIENT_GONE,
        }
    }
}
