//! Parsing and validation of the reply JSON accepted by `chttp_send_reply`
//! (DESIGN §8.2).

use base64::Engine;
use bytes::Bytes;
use http::StatusCode;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::{Map, Value};

use crate::ffi::config_json::Config;

/// A validated reply, already copied out of the caller's JSON string.
pub struct ReplyData {
    pub status: StatusCode,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Bytes,
}

const DEFAULT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

/// Parse and validate `reply_json`. Every error is an `INVALID_ARG` for the
/// caller; a human readable reason is returned for logging.
pub fn parse(text: &str, cfg: &Config) -> Result<ReplyData, String> {
    if text.len() > cfg.reply_json_limit() {
        return Err(format!(
            "reply json is {} bytes, limit is {}",
            text.len(),
            cfg.reply_json_limit()
        ));
    }
    if text.as_bytes().contains(&0) {
        return Err("reply json contains a raw NUL byte".to_string());
    }
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("reply json is invalid: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "reply root must be a JSON object".to_string())?;

    let status = parse_status(obj)?;
    let (mut headers, has_content_type) = parse_headers(obj, cfg.max_header_bytes)?;

    // 204 / 304 must not carry an entity; the body field is ignored entirely.
    let body = if status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED {
        Bytes::new()
    } else {
        parse_body(obj, cfg.max_reply_bytes)?
    };

    if !body.is_empty() && !has_content_type {
        headers.push((CONTENT_TYPE, HeaderValue::from_static(DEFAULT_CONTENT_TYPE)));
    }

    Ok(ReplyData {
        status,
        headers,
        body,
    })
}

fn parse_status(obj: &Map<String, Value>) -> Result<StatusCode, String> {
    let code: u64 = match obj.get("status") {
        None => 200,
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                u
            } else if let Some(i) = n.as_i64() {
                if i < 0 {
                    return Err(format!("status {i} is out of range 200..=599"));
                }
                i as u64
            } else {
                return Err("status must be a JSON integer".to_string());
            }
        }
        Some(_) => return Err("status must be a JSON integer".to_string()),
    };

    // `0` is an alias for 200. 1xx statuses are rejected as per spec.
    let code = if code == 0 { 200 } else { code };
    if !(200..=599).contains(&code) {
        return Err(format!("status {code} is out of range 200..=599"));
    }
    StatusCode::from_u16(code as u16).map_err(|_| format!("status {code} is invalid"))
}

/// Returns the header list plus whether a `content-type` header was supplied.
fn parse_headers(
    obj: &Map<String, Value>,
    max_header_bytes: usize,
) -> Result<(Vec<(HeaderName, HeaderValue)>, bool), String> {
    let mut out: Vec<(HeaderName, HeaderValue)> = Vec::new();
    let mut has_content_type = false;
    let mut total = 0usize;

    let headers = match obj.get("headers") {
        None | Some(Value::Null) => return Ok((out, false)),
        Some(Value::Object(map)) => map,
        Some(_) => return Err("headers must be a JSON object".to_string()),
    };

    for (name, value) in headers {
        if name.contains('\r') || name.contains('\n') {
            return Err(format!("header name {name:?} contains CR/LF"));
        }
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("header name {name:?} is invalid"))?;
        let normalized = header_name.as_str().to_string();

        // Hop-by-hop headers are owned by the library.
        if matches!(
            normalized.as_str(),
            "content-length" | "transfer-encoding" | "connection"
        ) {
            tracing::warn!(header = %normalized, "reply header is managed by the library, ignored");
            continue;
        }
        if normalized == "content-type" {
            has_content_type = true;
        }

        let values: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => {
                let mut v = Vec::with_capacity(items.len());
                for item in items {
                    v.push(
                        item.as_str()
                            .ok_or_else(|| "header array values must be strings".to_string())?,
                    );
                }
                v
            }
            _ => return Err(format!("header {name:?} must be a string or string array")),
        };

        // An empty array explicitly suppresses the header.
        if values.is_empty() {
            continue;
        }

        for raw in values {
            if raw.contains('\r') || raw.contains('\n') {
                return Err(format!("header {name:?} contains CR/LF"));
            }
            let header_value = HeaderValue::from_str(raw)
                .map_err(|_| format!("header {name:?} has an invalid value"))?;
            total = total.saturating_add(normalized.len() + 2 + header_value.as_bytes().len() + 2);
            if total > max_header_bytes {
                return Err(format!(
                    "serialized reply headers exceed max_header_bytes ({max_header_bytes})"
                ));
            }
            out.push((header_name.clone(), header_value));
        }
    }

    Ok((out, has_content_type))
}

fn parse_body(obj: &Map<String, Value>, max_reply_bytes: usize) -> Result<Bytes, String> {
    match obj.get("body") {
        None | Some(Value::Null) => Ok(Bytes::new()),
        Some(Value::String(s)) => {
            if s.len() > max_reply_bytes {
                return Err(format!(
                    "reply body is {} bytes, limit is {max_reply_bytes}",
                    s.len()
                ));
            }
            Ok(Bytes::from(s.clone().into_bytes()))
        }
        Some(Value::Object(map)) => {
            let encoding = map
                .get("encoding")
                .and_then(Value::as_str)
                .ok_or_else(|| "binary body requires string field 'encoding'".to_string())?;
            if encoding != "base64" {
                return Err(format!("unsupported body encoding {encoding:?}"));
            }
            let data = map
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| "binary body requires string field 'data'".to_string())?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| format!("invalid base64 body: {e}"))?;
            if decoded.len() > max_reply_bytes {
                return Err(format!(
                    "decoded reply body is {} bytes, limit is {max_reply_bytes}",
                    decoded.len()
                ));
            }
            Ok(Bytes::from(decoded))
        }
        Some(_) => Err("body must be a string, an object or null".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::config_json;

    fn cfg() -> Config {
        config_json::parse(
            br#"{"listen_addr":"127.0.0.1:0","max_reply_bytes":1024,"max_header_bytes":4096}"#,
        )
        .unwrap()
    }

    #[test]
    fn empty_object_is_empty_200() {
        let r = parse("{}", &cfg()).unwrap();
        assert_eq!(r.status, StatusCode::OK);
        assert!(r.body.is_empty());
        assert!(r.headers.is_empty());
    }

    #[test]
    fn text_body_and_multi_value_headers() {
        let r = parse(
            r#"{"status":201,"headers":{"set-cookie":["a=1","b=2"],"x-trace":"t"},"body":"hi"}"#,
            &cfg(),
        )
        .unwrap();
        assert_eq!(r.status, StatusCode::CREATED);
        assert_eq!(r.body, Bytes::from_static(b"hi"));
        // two set-cookie values + x-trace + the default content-type
        assert_eq!(r.headers.len(), 4);
        assert!(r.headers.iter().any(|(n, _)| n.as_str() == "content-type"));
    }

    #[test]
    fn base64_body_is_decoded() {
        let r = parse(
            r#"{"body":{"encoding":"base64","data":"aGVsbG8="}}"#,
            &cfg(),
        )
        .unwrap();
        assert_eq!(r.body, Bytes::from_static(b"hello"));
    }

    #[test]
    fn status_zero_maps_to_200_and_204_ignores_body() {
        assert_eq!(parse(r#"{"status":0}"#, &cfg()).unwrap().status, 200);
        let r = parse(r#"{"status":204,"body":"ignored"}"#, &cfg()).unwrap();
        assert!(r.body.is_empty());
    }

    #[test]
    fn invalid_replies_are_rejected() {
        let c = cfg();
        for bad in [
            "",
            "[]",
            r#"{"status":100}"#,
            r#"{"status":1.5}"#,
            r#"{"status":"200"}"#,
            r#"{"headers":[]}"#,
            r#"{"headers":{"x":"a\r\nb"}}"#,
            r#"{"headers":{"x":1}}"#,
            r#"{"body":{"encoding":"hex","data":"00"}}"#,
            r#"{"body":{"encoding":"base64"}}"#,
            r#"{"body":{"encoding":"base64","data":"!!!"}}"#,
            r#"{"body":42}"#,
        ] {
            assert!(parse(bad, &c).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn hop_by_hop_headers_are_dropped() {
        let r = parse(
            r#"{"headers":{"content-length":"99","connection":"keep-alive","x-a":"1"}}"#,
            &cfg(),
        )
        .unwrap();
        assert_eq!(r.headers.len(), 1);
        assert_eq!(r.headers[0].0.as_str(), "x-a");
    }
}
