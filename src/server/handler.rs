//! The request handler: parse, match, register, enqueue, wait for the C side,
//! then write the HTTP response.
//!
//! Creation order is important (DESIGN §2):
//! 1. acquire an `max_inflight` permit (503 `queue_full` otherwise),
//! 2. register the pending oneshot **before** enqueueing,
//! 3. enqueue non-blocking (503 `queue_full` on failure),
//! 4. wait on `reply / shutdown / total timeout / lease expiry`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, StatusCode, Version};
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, oneshot};

use crate::error::Reason;
use crate::handle::Inner;
use crate::lease_signal::LeaseSignal;
use crate::payload::{ParsedParts, Payload, RawParts};
use crate::pending::{PendingEntry, ReplyMsg};
use crate::queue::QueuedRequest;
use crate::reply_json::ReplyData;
use crate::server::PeerAddr;
use crate::server::WriteDeadline;
use crate::server::head::{self, RawHead};
use crate::server::ids;
use crate::server::query;

/// Axum fallback handler for every method and path.
pub async fn handle(State(inner): State<Arc<Inner>>, req: Request) -> Response {
    let started = Instant::now();
    let deadline = started + inner.config.request_timeout();
    let (parts, body) = req.into_parts();

    // The same deadline bounds the response write (enforced by `TeeStream`).
    let write_deadline = parts.extensions.get::<WriteDeadline>().cloned();
    if let Some(write_deadline) = &write_deadline {
        write_deadline.set(deadline);
    }

    let raw_head = parts.extensions.get::<RawHead>();
    // The header block (everything after the request line) is limited by
    // `max_header_bytes`; a complete head that exceeds it is rejected with 431.
    if let Some(raw) = raw_head {
        let header_bytes = header_block_len(&raw.0);
        if header_bytes > inner.config.max_header_bytes {
            tracing::warn!(
                header_bytes,
                limit = inner.config.max_header_bytes,
                "request head too large"
            );
            return error_response(
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "header_too_large",
                None,
            )
            .with_close();
        }
    }

    let body = match read_body(body, inner.config.max_body_bytes).await {
        Ok(body) => body,
        Err(BodyError::TooLarge) => {
            tracing::warn!(
                limit = inner.config.max_body_bytes,
                "request body too large"
            );
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", None)
                .with_close();
        }
        Err(BodyError::Read(error)) => {
            tracing::warn!(%error, "failed to read request body");
            return error_response(StatusCode::BAD_REQUEST, "bad_request", None).with_close();
        }
    };

    let raw = build_raw(raw_head, &parts);
    let host = header_first(&parts.headers, "host");
    let (path, query_string, authority, uri) = split_target(&raw.request_target, host.as_deref());
    let (matched_route, path_params) = match inner.routes.matches(&path) {
        Some((pattern, params)) => (Some(pattern), params),
        None => (None, Vec::new()),
    };

    let parsed = ParsedParts {
        method: parts.method.as_str().to_uppercase(),
        scheme: "http".to_string(),
        authority,
        uri,
        path,
        query_string: query_string.clone(),
        query: query::parse_query(&query_string),
        matched_route,
        path_params,
        http_version: version_str(parts.version).to_string(),
        peer_addr: parts
            .extensions
            .get::<PeerAddr>()
            .map(|addr| addr.0.to_string())
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)).to_string()),
        headers: group_headers(&parts.headers),
        body_len: body.len(),
    };

    let requested_id = header_first(&parts.headers, "x-request-id");
    let id = ids::normalize(&inner.ids, requested_id.as_deref());

    if inner.is_closing() {
        inner.ids.remove(&id);
        tracing::warn!(request_id = %id, "rejecting request during shutdown");
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "shutting_down", Some(&id));
    }

    // Back-pressure: at most `max_inflight` requests may be queued or in flight.
    let permit = match inner.sem.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            inner.ids.remove(&id);
            tracing::warn!(request_id = %id, "max_inflight reached");
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "queue_full", Some(&id));
        }
    };

    let payload = Arc::new(Payload::new(id.clone(), raw, parsed, body, deadline));
    let signal = LeaseSignal::new();
    let (tx, rx) = oneshot::channel();
    inner.pending.insert(id.clone(), PendingEntry::new(tx));

    if inner
        .queue_tx
        .try_send(QueuedRequest {
            id: id.clone(),
            payload,
            signal: signal.clone(),
        })
        .is_err()
    {
        inner.pending.remove(&id);
        inner.ids.remove(&id);
        tracing::warn!(request_id = %id, "request queue is full");
        return with_permit(
            error_response(StatusCode::SERVICE_UNAVAILABLE, "queue_full", Some(&id)),
            permit,
            write_deadline,
        );
    }

    let guard = RequestGuard::new(inner.clone(), id.clone());
    let mut shutdown_rx = inner.shutdown_tx.subscribe();
    let lease_rx = signal.subscribe();

    let outcome = tokio::select! {
        biased;
        message = rx => Outcome::Message(message),
        _ = super::wait_shutdown(&mut shutdown_rx) => Outcome::Shutdown,
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Outcome::Timeout,
        _ = crate::lease_signal::wait_expiry(lease_rx) => Outcome::LeaseExpired,
    };

    let (response, reason) = match outcome {
        Outcome::Message(Ok(ReplyMsg::Reply(data))) => (build_reply(data, &id), Reason::Finalized),
        Outcome::Message(Ok(ReplyMsg::Abandoned)) => (
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "request_abandoned",
                Some(&id),
            ),
            Reason::LeaseExpired,
        ),
        Outcome::Message(Ok(ReplyMsg::BadReply)) => (
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "bad_reply", Some(&id)),
            Reason::Finalized,
        ),
        Outcome::Message(Ok(ReplyMsg::ShuttingDown)) | Outcome::Shutdown => (
            error_response(StatusCode::SERVICE_UNAVAILABLE, "shutting_down", Some(&id)),
            Reason::Finalized,
        ),
        Outcome::Message(Err(_)) => {
            // The sender was dropped without a reply (free / cleanup task).
            if inner.is_closing() {
                (
                    error_response(StatusCode::SERVICE_UNAVAILABLE, "shutting_down", Some(&id)),
                    Reason::Finalized,
                )
            } else {
                (
                    error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "request_abandoned",
                        Some(&id),
                    ),
                    Reason::LeaseExpired,
                )
            }
        }
        Outcome::Timeout => (
            error_response(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout", Some(&id)),
            Reason::RequestTimeout,
        ),
        Outcome::LeaseExpired => (
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "request_abandoned",
                Some(&id),
            ),
            Reason::LeaseExpired,
        ),
    };

    cleanup(&inner, &id, reason);
    guard.disarm();

    with_permit(response, permit, write_deadline)
}

enum Outcome {
    Message(Result<ReplyMsg, oneshot::error::RecvError>),
    Shutdown,
    Timeout,
    LeaseExpired,
}

enum BodyError {
    TooLarge,
    Read(String),
}

/// Read the whole request body, enforcing `max_body_bytes`.
async fn read_body(mut body: Body, limit: usize) -> Result<Bytes, BodyError> {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        match body.frame().await {
            None => break,
            Some(Err(error)) => return Err(BodyError::Read(error.to_string())),
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    if buffer.len().saturating_add(data.len()) > limit {
                        return Err(BodyError::TooLarge);
                    }
                    buffer.extend_from_slice(data);
                }
            }
        }
    }
    Ok(Bytes::from(buffer))
}

/// Size of the header block of a captured head: everything after the request
/// line, including the terminating CRLF.
fn header_block_len(head: &[u8]) -> usize {
    match head.windows(2).position(|window| window == b"\r\n") {
        Some(position) => head.len() - (position + 2),
        None => head.len(),
    }
}

/// Build the `raw` layer from the recorded head, with a best-effort fallback
/// when the head could not be captured (e.g. pipelined request).
fn build_raw(raw: Option<&RawHead>, parts: &http::request::Parts) -> RawParts {
    if let Some(raw) = raw {
        if let Some(parsed) = head::parse_head(&raw.0) {
            return RawParts {
                request_line: parsed.request_line,
                method: parsed.method,
                request_target: parsed.request_target,
                http_version: parsed.http_version,
                header_lines: parsed.header_lines,
            };
        }
    }

    let version = version_str(parts.version);
    let target = parts.uri.to_string();
    let mut header_lines = Vec::with_capacity(parts.headers.len());
    for (name, value) in parts.headers.iter() {
        header_lines.push(format!(
            "{}: {}",
            name.as_str(),
            String::from_utf8_lossy(value.as_bytes())
        ));
    }
    RawParts {
        request_line: format!("{} {} {}", parts.method, target, version),
        method: parts.method.to_string(),
        request_target: target,
        http_version: version.to_string(),
        header_lines,
    }
}

/// Split a request-target into `(path, query_string, authority, normalized_uri)`.
fn split_target(target: &str, host: Option<&str>) -> (String, String, Option<String>, String) {
    let host = host.map(str::to_string);

    if target == "*" {
        return ("*".to_string(), String::new(), host, "*".to_string());
    }

    if target.starts_with("http://") || target.starts_with("https://") {
        if let Ok(uri) = target.parse::<http::Uri>() {
            let path = if uri.path().is_empty() {
                "/".to_string()
            } else {
                uri.path().to_string()
            };
            let query = uri.query().unwrap_or("").to_string();
            let authority = uri
                .authority()
                .map(|value| value.to_string())
                .or_else(|| host.clone());
            let normalized = if query.is_empty() {
                path.clone()
            } else {
                format!("{path}?{query}")
            };
            return (path, query, authority, normalized);
        }
    }

    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target.to_string(), String::new()),
    };
    let path = if path.is_empty() {
        "/".to_string()
    } else {
        path
    };
    let normalized = if query.is_empty() {
        path.clone()
    } else {
        format!("{path}?{query}")
    };
    (path, query, host, normalized)
}

/// Group `HeaderMap` entries by lower-case name; values are always arrays.
fn group_headers(headers: &HeaderMap) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (name, value) in headers.iter() {
        let key = name.as_str().to_string();
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match index.get(&key) {
            Some(&position) => out[position].1.push(value),
            None => {
                index.insert(key.clone(), out.len());
                out.push((key, vec![value]));
            }
        }
    }
    out
}

fn header_first(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

fn version_str(version: Version) -> &'static str {
    match version {
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2.0",
        Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

fn build_reply(data: ReplyData, id: &str) -> Response {
    let mut builder = Response::builder().status(data.status);
    for (name, value) in data.headers {
        builder = builder.header(name, value);
    }
    match builder.body(Body::from(data.body)) {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(request_id = %id, %error, "failed to build response");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", Some(id))
        }
    }
}

/// Error responses always carry the request id (body and `x-request-id` header)
/// when it is known.
fn error_response(status: StatusCode, code: &str, id: Option<&str>) -> Response {
    let body = match id {
        Some(id) => serde_json::json!({"error": code, "request_id": id}).to_string(),
        None => serde_json::json!({"error": code}).to_string(),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8");
    if let Some(id) = id {
        if let Ok(value) = HeaderValue::from_str(id) {
            builder = builder.header("x-request-id", value);
        }
        tracing::warn!(request_id = %id, error = code, "request finished with an error");
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// 500 `internal` response used when the handler panics.
pub(crate) fn internal_error_response() -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", None)
}

trait CloseResponse {
    /// Mark the connection as non-reusable (body was not fully consumed).
    fn with_close(self) -> Response;
}

impl CloseResponse for Response {
    fn with_close(mut self) -> Response {
        self.headers_mut()
            .insert(http::header::CONNECTION, HeaderValue::from_static("close"));
        self
    }
}

/// Remove lease / pending entries and record the terminal reason.
fn cleanup(inner: &Inner, id: &str, reason: Reason) {
    inner.leases.remove(id);
    inner.pending.remove(id);
    inner.record_reason_if_absent(id, reason);
    inner.ids.remove(id);
}

/// Drop guard used when the handler future is cancelled (client disconnect):
/// it releases the id and reports `CLIENT_GONE` for later FFI calls.
struct RequestGuard {
    inner: Arc<Inner>,
    id: String,
    armed: bool,
}

impl RequestGuard {
    fn new(inner: Arc<Inner>, id: String) -> Self {
        Self {
            inner,
            id,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.inner
            .record_reason_if_absent(&self.id, Reason::ClientGone);
        self.inner.pending.remove(&self.id);
        self.inner.leases.remove(&self.id);
        self.inner.ids.remove(&self.id);
        tracing::debug!(request_id = %self.id, "handler cancelled, client gone");
    }
}

/// Response body wrapper that keeps the `max_inflight` permit alive until the
/// body has been written out (or the connection has been closed).
struct PermitBody {
    inner: Body,
    _permit: OwnedSemaphorePermit,
    /// Cleared once the response has been written, so a later request on the
    /// same keep-alive connection is not bound by this deadline.
    write_deadline: Option<WriteDeadline>,
}

impl http_body::Body for PermitBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for PermitBody {
    fn drop(&mut self) {
        if let Some(deadline) = &self.write_deadline {
            deadline.clear();
        }
    }
}

fn with_permit(
    response: Response,
    permit: OwnedSemaphorePermit,
    write_deadline: Option<WriteDeadline>,
) -> Response {
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(PermitBody {
            inner: body,
            _permit: permit,
            write_deadline,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_origin_form() {
        let (path, query, authority, uri) =
            split_target("/users/42/orders?page=2", Some("example.com"));
        assert_eq!(path, "/users/42/orders");
        assert_eq!(query, "page=2");
        assert_eq!(authority.as_deref(), Some("example.com"));
        assert_eq!(uri, "/users/42/orders?page=2");
    }

    #[test]
    fn split_absolute_form() {
        let (path, query, authority, uri) =
            split_target("http://api.local/a/b?x=1", Some("ignored"));
        assert_eq!(path, "/a/b");
        assert_eq!(query, "x=1");
        assert_eq!(authority.as_deref(), Some("api.local"));
        assert_eq!(uri, "/a/b?x=1");
    }

    #[test]
    fn split_asterisk_form() {
        let (path, query, authority, uri) = split_target("*", Some("h:1"));
        assert_eq!(path, "*");
        assert!(query.is_empty());
        assert_eq!(authority.as_deref(), Some("h:1"));
        assert_eq!(uri, "*");
    }

    #[test]
    fn header_block_excludes_the_request_line() {
        let head = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(header_block_len(head), "Host: x\r\n\r\n".len());
    }
}
