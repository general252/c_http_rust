//! 原始 HTTP 请求头捕获。
//!
//! hyper 不会暴露原始的 header 字节（名称会被小写化并规范化），
//! 因此每个接受的连接都被包装在一个小型记录流中。从 socket 读取到的
//! 第一个以 `\r\n\r\n` 结尾的块会被逐字保留，
//! 之后用于 `get_meta` 的 `raw` 层。
//!
//! 只有在预期请求头时记录才处于激活状态；body 字节会被忽略
//! （它们属于上一个请求），并且当上一个请求的服务 future 完成时，
//! 记录器会重新启用。

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

/// 原始请求头字节，由连接服务插入到
/// 请求 extensions 中。
#[derive(Clone)]
pub struct RawHead(pub Vec<u8>);

/// 请求头逐字保留的各个部分。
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
    /// 预期下一个请求头时为 `true`；
    /// 正在读取当前请求 body 时为 `false`。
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

    /// 记录从 socket 读取的字节（由 `TeeStream` 调用）。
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
            // 请求头之后的所有内容都属于 body；停止记录，
            // 直到 handler 完成当前请求。
            state.buf.clear();
            state.recording = false;
            return;
        }

        // 永不结束的请求头会无限制增长。hyper 会执行自身的 header 限制并返回 431；
        // 这里只需停止记录。
        if state.buf.len() > self.limit {
            tracing::warn!(
                limit = self.limit,
                "request head exceeded max_header_bytes without terminating"
            );
            state.buf.clear();
            state.recording = false;
        }
    }

    /// 取出属于即将被服务的请求的请求头。
    pub fn take_head(&self) -> Option<Vec<u8>> {
        self.state.lock().heads.pop_front()
    }

    /// 为同一（keep-alive）连接上的下一个请求重新启用记录。
    pub fn arm(&self) {
        let mut state = self.state.lock();
        state.recording = true;
        state.buf.clear();
    }
}

fn find_terminator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 将捕获的请求头拆分为请求行和 header 行。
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
