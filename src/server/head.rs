//! Raw HTTP head capture.
//!
//! hyper does not expose the original header bytes (names are lower-cased and
//! normalized), so every accepted connection is wrapped in a small recording
//! stream. The first `\r\n\r\n` terminated block read from the socket is kept
//! verbatim and later used for the `raw` layer of `get_meta`.
//!
//! Recording is only active while a head is expected; body bytes are ignored
//! (they belong to the previous request) and the recorder is re-armed when the
//! service future for the previous request completes.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

/// Raw request head bytes, inserted into the request extensions by the
/// connection service.
#[derive(Clone)]
pub struct RawHead(pub Vec<u8>);

/// Verbatim pieces of a request head.
pub struct HeadParts {
    pub request_line: String,
    pub method: String,
    pub request_target: String,
    pub http_version: String,
    pub header_lines: Vec<String>,
}

struct RecState {
    buf: Vec<u8>,
    heads: VecDeque<Vec<u8>>,
    /// `true` while the next request head is expected; `false` while the body
    /// of the current request is being read.
    recording: bool,
}

pub struct HeadRecorder {
    limit: usize,
    state: Mutex<RecState>,
}

impl HeadRecorder {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            state: Mutex::new(RecState {
                buf: Vec::new(),
                heads: VecDeque::new(),
                recording: true,
            }),
        })
    }

    /// Record bytes read from the socket (called from `TeeStream`).
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        if !state.recording {
            return;
        }
        state.buf.extend_from_slice(bytes);

        if let Some(position) = find_terminator(&state.buf) {
            let head: Vec<u8> = state.buf.drain(..position + 4).collect();
            state.heads.push_back(head);
            // Everything after the head belongs to the body; stop recording
            // until the handler is done with this request.
            state.buf.clear();
            state.recording = false;
            return;
        }

        // A head that never terminates would grow without bound. hyper enforces
        // its own header limit and answers 431; here we simply stop recording.
        if state.buf.len() > self.limit {
            tracing::warn!(
                limit = self.limit,
                "request head exceeded max_header_bytes without terminating"
            );
            state.buf.clear();
            state.recording = false;
        }
    }

    /// Pop the head belonging to the request that is about to be served.
    pub fn take_head(&self) -> Option<Vec<u8>> {
        self.state.lock().heads.pop_front()
    }

    /// Re-arm for the next request on the same (keep-alive) connection.
    pub fn arm(&self) {
        let mut state = self.state.lock();
        state.recording = true;
        state.buf.clear();
    }
}

fn find_terminator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Split a captured head into its request line and header lines.
pub fn parse_head(head: &[u8]) -> Option<HeadParts> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?.trim_end_matches('\r').to_string();
    if request_line.is_empty() {
        return None;
    }
    let header_lines: Vec<String> = lines
        .filter(|line| !line.is_empty())
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();

    let mut fields = request_line.splitn(3, ' ');
    let method = fields.next().unwrap_or_default().to_string();
    let request_target = fields.next().unwrap_or_default().to_string();
    let http_version = fields.next().unwrap_or("HTTP/1.1").to_string();

    Some(HeadParts {
        request_line,
        method,
        request_target,
        http_version,
        header_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_one_head_and_ignores_body() {
        let recorder = HeadRecorder::new(1024);
        recorder.push(b"GET /a HTTP/1.1\r\nHost: x\r\n\r\nBODY");
        let head = recorder.take_head().unwrap();
        assert!(head.starts_with(b"GET /a HTTP/1.1\r\n"));
        recorder.push(b"more body bytes\r\n\r\n");
        assert!(recorder.take_head().is_none());

        recorder.arm();
        recorder.push(b"POST /b HTTP/1.1\r\nHost: y\r\n\r\n");
        let head = recorder.take_head().unwrap();
        assert!(String::from_utf8_lossy(&head).starts_with("POST /b"));
    }

    #[test]
    fn head_split_across_reads_is_assembled() {
        let recorder = HeadRecorder::new(1024);
        recorder.push(b"GET /a HT");
        recorder.push(b"TP/1.1\r\nHo");
        recorder.push(b"st: x\r\n\r\n");
        let head = recorder.take_head().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head),
            "GET /a HTTP/1.1\r\nHost: x\r\n\r\n"
        );
    }

    #[test]
    fn parse_keeps_case_and_duplicates() {
        let parts =
            parse_head(b"GET /x?q=1 HTTP/1.1\r\nHost: a\r\nX-Dup: 1\r\nX-Dup: 2\r\n\r\n").unwrap();
        assert_eq!(parts.request_line, "GET /x?q=1 HTTP/1.1");
        assert_eq!(parts.method, "GET");
        assert_eq!(parts.request_target, "/x?q=1");
        assert_eq!(parts.header_lines, vec!["Host: a", "X-Dup: 1", "X-Dup: 2"]);
    }
}
