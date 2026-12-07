//! The immutable per-request payload shared between the HTTP handler, the
//! queue, the lease table and the FFI read paths.

use std::sync::OnceLock;
use std::time::Instant;

use bytes::Bytes;

/// "Raw" layer: exactly what arrived on the wire, kept for debugging and
/// packet-capture reconciliation.
#[derive(Clone, Debug)]
pub struct RawParts {
    pub request_line: String,
    pub method: String,
    pub request_target: String,
    pub http_version: String,
    /// Header lines as `"Name: Value"`, preserving case, order, duplicates and
    /// inner whitespace, without the trailing CRLF.
    pub header_lines: Vec<String>,
}

/// "Parsed" layer: normalized values business code should rely on.
#[derive(Clone, Debug)]
pub struct ParsedParts {
    pub method: String,
    pub scheme: String,
    pub authority: Option<String>,
    pub uri: String,
    pub path: String,
    pub query_string: String,
    /// Query parameters in first-seen order; values are always arrays.
    pub query: Vec<(String, Vec<String>)>,
    pub matched_route: Option<String>,
    /// Captured path parameters in pattern order (values percent-decoded).
    pub path_params: Vec<(String, String)>,
    pub http_version: String,
    pub peer_addr: String,
    /// Request headers grouped by lower-case name; values are always arrays.
    pub headers: Vec<(String, Vec<String>)>,
    pub body_len: usize,
}

/// A request that has been fully read off the socket.
pub struct Payload {
    pub id: String,
    pub raw: RawParts,
    pub parsed: ParsedParts,
    pub body: Bytes,
    /// Absolute deadline for the whole request (handler receive time +
    /// `request_timeout_ms`); limits the lease as well.
    pub deadline: Instant,
    /// Lazily serialized `get_meta` JSON, reused by probes and real reads.
    meta_cache: OnceLock<String>,
}

impl Payload {
    pub fn new(
        id: String,
        raw: RawParts,
        parsed: ParsedParts,
        body: Bytes,
        deadline: Instant,
    ) -> Self {
        Self {
            id,
            raw,
            parsed,
            body,
            deadline,
            meta_cache: OnceLock::new(),
        }
    }

    /// Serialize (once) and return the metadata JSON.
    pub fn meta_json(&self) -> &str {
        self.meta_cache.get_or_init(|| crate::json::meta_json(self))
    }
}
