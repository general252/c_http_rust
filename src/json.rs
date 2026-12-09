//! `chttp_get_meta` 返回的请求元数据 JSON 的序列化
//! （DESIGN §8.1）。`body` 刻意不属于该文档；它由 `chttp_get_body`
//! 以 `raw` 字节形式交付。

use serde_json::{Map, Value};

use crate::payload::Payload;

/// 构建顶层 `{request_id, raw, parsed}` 文档。
pub fn meta_json(payload: &Payload) -> String {
    let parsed = &payload.parsed;

    let mut query = Map::new();
    for (key, values) in &parsed.query {
        query.insert(
            key.clone(),
            Value::Array(values.iter().cloned().map(Value::String).collect()),
        );
    }

    let mut params = Map::new();
    for (key, value) in &parsed.path_params {
        params.insert(key.clone(), Value::String(value.clone()));
    }

    let mut headers = Map::new();
    for (key, values) in &parsed.headers {
        headers.insert(
            key.clone(),
            Value::Array(values.iter().cloned().map(Value::String).collect()),
        );
    }

    let doc = serde_json::json!({
        "request_id": payload.id,
        "raw": {
            "request_line": payload.raw.request_line,
            "method": payload.raw.method,
            "request_target": payload.raw.request_target,
            "http_version": payload.raw.http_version,
            "header_lines": payload.raw.header_lines,
        },
        "parsed": {
            "method": parsed.method,
            "scheme": parsed.scheme,
            "authority": parsed.authority,
            "uri": parsed.uri,
            "path": parsed.path,
            "query_string": parsed.query_string,
            "query": Value::Object(query),
            "matched_route": parsed.matched_route,
            "path_params": Value::Object(params),
            "http_version": parsed.http_version,
            "peer_addr": parsed.peer_addr,
            "headers": Value::Object(headers),
            "body_len": parsed.body_len,
        }
    });

    // 采用美化打印（2 空格缩进），使交给 C 的 JSON 在日志和调试工具中可读。
    // `Value` 的序列化不会失败。
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
}
