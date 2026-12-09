//! 不可变的每请求 `Payload`，由 HTTP 处理器、队列、租约表和 FFI 读取路径
//! 共享。

use std::sync::OnceLock;
use std::time::Instant;

use bytes::Bytes;

/// `raw` 层：线上实际到达的内容，保留用于调试和
/// 抓包比对。
#[derive(Clone, Debug)]
pub struct RawParts {
    pub request_line: String,
    pub method: String,
    pub request_target: String,
    pub http_version: String,
    /// 头行采用 `"Name: Value"` 形式，保留大小写、顺序、重复项和内部空白，
    /// 不包含末尾的 CRLF。
    pub header_lines: Vec<String>,
}

/// `parsed` 层：业务代码应当依赖的规范化值。
#[derive(Clone, Debug)]
pub struct ParsedParts {
    pub method: String,
    pub scheme: String,
    pub authority: Option<String>,
    pub uri: String,
    pub path: String,
    pub query_string: String,
    /// 按首次出现顺序排列的查询参数；值始终是数组。
    pub query: Vec<(String, Vec<String>)>,
    pub matched_route: Option<String>,
    /// 按模式顺序捕获的路径参数（值已做百分号解码）。
    pub path_params: Vec<(String, String)>,
    pub http_version: String,
    pub peer_addr: String,
    /// 按小写名称分组的请求头；值始终是数组。
    pub headers: Vec<(String, Vec<String>)>,
    pub body_len: usize,
}

/// 已从套接字完整读取的请求。
pub struct Payload {
    pub id: String,
    pub raw: RawParts,
    pub parsed: ParsedParts,
    pub body: Bytes,
    /// 整个请求的绝对截止时间（处理器接收时间 +
    /// `request_timeout_ms`）；同时也限制租约。
    pub deadline: Instant,
    /// 延迟序列化的 `get_meta` JSON，供探测和真实读取复用。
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

    /// 序列化（仅一次）并返回元数据 JSON。
    pub fn meta_json(&self) -> &str {
        self.meta_cache.get_or_init(|| crate::json::meta_json(self))
    }
}
