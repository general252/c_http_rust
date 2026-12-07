//! Serialization of the request metadata JSON returned by `chttp_get_meta`
//! (DESIGN §8.1). The body is deliberately not part of this document; it is
//! delivered as raw bytes by `chttp_get_body`.

use serde_json::{Map, Value};

use crate::payload::Payload;

/// Build the top-level `{request_id, raw, parsed}` document.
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

    // Pretty-printed (2-space indent) so the JSON handed to C is readable in
    // logs and debugging tools. Serialization of a `Value` cannot fail.
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
}
