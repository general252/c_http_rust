//! Parsing and validation of the configuration JSON accepted by `chttp_init`.
//!
//! Rules (see DESIGN §8.3):
//! * root must be a JSON object;
//! * `listen_addr` is mandatory;
//! * all other fields are optional, `0` means "use the default" for numeric
//!   fields and unknown fields are ignored;
//! * numeric fields must be JSON integers (no floats, booleans or strings).

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Map, Value};

/// Maximum accepted byte length of the configuration JSON (without NUL).
pub const MAX_CONFIG_BYTES: usize = 2 * 1024 * 1024;
/// Maximum accepted byte length of all route patterns combined.
pub const MAX_PATTERN_BYTES: usize = 1024 * 1024;
/// Maximum number of route patterns.
pub const MAX_PATTERNS: usize = 4096;

const DEFAULT_QUEUE_CAPACITY: u64 = 1024;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_LEASE_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_MAX_HEADER_BYTES: u64 = 64 * 1024;
const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;

/// Fully validated configuration, copied out of the caller's JSON string.
#[derive(Clone, Debug)]
pub struct Config {
    pub listen_addr: String,
    pub log_filter: Option<String>,
    pub worker_threads: usize,
    pub queue_capacity: usize,
    pub max_inflight: usize,
    pub request_timeout_ms: u64,
    pub lease_timeout_ms: u64,
    pub max_body_bytes: usize,
    pub max_header_bytes: usize,
    pub shutdown_timeout_ms: u64,
    pub max_reply_bytes: usize,
    pub route_patterns: Vec<String>,
}

impl Config {
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms)
    }

    pub fn lease_timeout(&self) -> Duration {
        Duration::from_millis(self.lease_timeout_ms)
    }

    pub fn shutdown_timeout(&self) -> Duration {
        Duration::from_millis(self.shutdown_timeout_ms)
    }

    /// Upper bound for the raw `reply_json` byte length (without NUL), derived
    /// from the configured limits instead of adding a new configuration field.
    pub fn reply_json_limit(&self) -> usize {
        self.max_reply_bytes
            .saturating_mul(4)
            .saturating_div(3)
            .saturating_add(self.max_header_bytes)
            .saturating_add(64 * 1024)
    }
}

/// Parse and validate the configuration JSON bytes (without the trailing NUL).
pub fn parse(bytes: &[u8]) -> Result<Config, String> {
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "config json is {} bytes, limit is {MAX_CONFIG_BYTES}",
            bytes.len()
        ));
    }
    if bytes.contains(&0) {
        return Err("config json contains a raw NUL byte".to_string());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "config json is not valid UTF-8")?;
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("config json is invalid: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "config root must be a JSON object".to_string())?;

    let listen_addr = match obj.get("listen_addr") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::String(_)) => return Err("listen_addr must not be empty".to_string()),
        Some(_) => return Err("listen_addr must be a string".to_string()),
        None => return Err("listen_addr is required".to_string()),
    };
    let _: SocketAddr = listen_addr
        .parse()
        .map_err(|_| format!("listen_addr '{listen_addr}' is not a valid socket address"))?;

    let log_filter = match obj.get("log_filter") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        Some(_) => return Err("log_filter must be a string or null".to_string()),
    };

    // `worker_threads == 0` means "auto" (available parallelism).
    let worker_threads = match opt_int(obj, "worker_threads")? {
        None | Some(0) => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        Some(n) => {
            check_range("worker_threads", n, 1, 1024)?;
            n as usize
        }
    };

    let queue_capacity = match opt_int(obj, "queue_capacity")? {
        None | Some(0) => DEFAULT_QUEUE_CAPACITY as usize,
        Some(n) => {
            check_range("queue_capacity", n, 1, 1_000_000)?;
            n as usize
        }
    };

    let max_inflight = match opt_int(obj, "max_inflight")? {
        None | Some(0) => queue_capacity.saturating_mul(2),
        Some(n) => {
            check_range("max_inflight", n, 1, 10_000_000)?;
            n as usize
        }
    };

    let request_timeout_ms = match opt_int(obj, "request_timeout_ms")? {
        None | Some(0) => DEFAULT_REQUEST_TIMEOUT_MS,
        Some(n) => {
            check_range("request_timeout_ms", n, 1, 86_400_000)?;
            n
        }
    };

    let lease_timeout_ms = match opt_int(obj, "lease_timeout_ms")? {
        None | Some(0) => DEFAULT_LEASE_TIMEOUT_MS,
        Some(n) => {
            check_range("lease_timeout_ms", n, 1, u64::MAX)?;
            n
        }
    };

    let max_body_bytes = match opt_int(obj, "max_body_bytes")? {
        None | Some(0) => DEFAULT_MAX_BODY_BYTES,
        Some(n) => {
            check_range("max_body_bytes", n, 1, u64::MAX)?;
            n
        }
    };
    let max_body_bytes = usize::try_from(max_body_bytes)
        .map_err(|_| "max_body_bytes does not fit into size_t".to_string())?;

    let max_header_bytes = match opt_int(obj, "max_header_bytes")? {
        None | Some(0) => DEFAULT_MAX_HEADER_BYTES,
        Some(n) => {
            check_range("max_header_bytes", n, 1, u64::MAX)?;
            n
        }
    };
    let max_header_bytes = usize::try_from(max_header_bytes)
        .map_err(|_| "max_header_bytes does not fit into size_t".to_string())?;

    let shutdown_timeout_ms = match opt_int(obj, "shutdown_timeout_ms")? {
        None | Some(0) => DEFAULT_SHUTDOWN_TIMEOUT_MS,
        Some(n) => {
            check_range("shutdown_timeout_ms", n, 1, u64::MAX)?;
            n
        }
    };

    let max_reply_bytes = match opt_int(obj, "max_reply_bytes")? {
        None | Some(0) => DEFAULT_MAX_REPLY_BYTES,
        Some(n) => {
            check_range("max_reply_bytes", n, 1, u64::MAX)?;
            n
        }
    };
    let max_reply_bytes = usize::try_from(max_reply_bytes)
        .map_err(|_| "max_reply_bytes does not fit into size_t".to_string())?;

    let route_patterns = parse_patterns(obj.get("route_patterns"))?;

    Ok(Config {
        listen_addr,
        log_filter,
        worker_threads,
        queue_capacity,
        max_inflight,
        request_timeout_ms,
        lease_timeout_ms,
        max_body_bytes,
        max_header_bytes,
        shutdown_timeout_ms,
        max_reply_bytes,
        route_patterns,
    })
}

/// Read an optional JSON integer field. `Value::Null` is not an integer and is
/// therefore rejected; missing fields return `None`.
fn opt_int(obj: &Map<String, Value>, name: &str) -> Result<Option<u64>, String> {
    match obj.get(name) {
        None => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{name} must be a non-negative JSON integer")),
        Some(_) => Err(format!("{name} must be a JSON integer")),
    }
}

fn check_range(name: &str, value: u64, min: u64, max: u64) -> Result<(), String> {
    if value < min || value > max {
        Err(format!("{name} must be within {min}..={max}, got {value}"))
    } else {
        Ok(())
    }
}

/// `route_patterns` accepts a JSON array of strings or a single newline
/// separated string. Entries are trimmed, empty entries are skipped.
fn parse_patterns(value: Option<&Value>) -> Result<Vec<String>, String> {
    let mut patterns: Vec<String> = Vec::new();
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| "route_patterns entries must be strings".to_string())?;
                push_pattern(&mut patterns, s)?;
            }
        }
        Some(Value::String(s)) => {
            for line in s.split('\n') {
                push_pattern(&mut patterns, line)?;
            }
        }
        Some(_) => {
            return Err("route_patterns must be an array of strings or a string".to_string());
        }
    }

    let total: usize = patterns.iter().map(|p| p.len()).sum();
    if total > MAX_PATTERN_BYTES {
        return Err(format!(
            "route_patterns use {total} bytes, limit is {MAX_PATTERN_BYTES}"
        ));
    }
    if patterns.len() > MAX_PATTERNS {
        return Err(format!(
            "route_patterns contain {} entries, limit is {MAX_PATTERNS}",
            patterns.len()
        ));
    }
    Ok(patterns)
}

fn push_pattern(patterns: &mut Vec<String>, raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    validate_pattern(trimmed)?;
    if patterns.iter().any(|p| p == trimmed) {
        return Err(format!("duplicate route pattern '{trimmed}'"));
    }
    patterns.push(trimmed.to_string());
    Ok(())
}

/// Light-weight syntax validation performed in addition to `matchit`'s own
/// checks: balanced braces, non-empty parameter names, unique names, catch-all
/// only as the last segment.
fn validate_pattern(pattern: &str) -> Result<(), String> {
    if !pattern.starts_with('/') {
        return Err(format!("route pattern '{pattern}' must start with '/'"));
    }

    let mut names: Vec<&str> = Vec::new();
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'}' => return Err(format!("route pattern '{pattern}' has an unmatched '}}'")),
            b'{' => {
                let close = pattern[i + 1..]
                    .find('}')
                    .ok_or_else(|| format!("route pattern '{pattern}' has an unclosed '{{'"))?;
                let raw_name = &pattern[i + 1..i + 1 + close];
                let (name, catch_all) = match raw_name.strip_prefix('*') {
                    Some(rest) => (rest, true),
                    None => (raw_name, false),
                };
                if name.is_empty() {
                    return Err(format!(
                        "route pattern '{pattern}' has an empty parameter name"
                    ));
                }
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!(
                        "route pattern '{pattern}' has an invalid parameter name '{name}'"
                    ));
                }
                if names.contains(&name) {
                    return Err(format!(
                        "route pattern '{pattern}' repeats parameter '{name}'"
                    ));
                }
                names.push(name);
                let end = i + 1 + close;
                if catch_all && end + 1 != pattern.len() {
                    return Err(format!(
                        "route pattern '{pattern}' must place the catch-all last"
                    ));
                }
                i = end + 1;
            }
            _ => i += 1,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(s: &str) -> Result<Config, String> {
        parse(s.as_bytes())
    }

    #[test]
    fn minimal_config_uses_defaults() {
        let cfg = parse_str(r#"{"listen_addr":"127.0.0.1:8080"}"#).unwrap();
        assert_eq!(cfg.queue_capacity, 1024);
        assert_eq!(cfg.max_inflight, 2048);
        assert_eq!(cfg.request_timeout_ms, 30_000);
        assert_eq!(cfg.lease_timeout_ms, 5_000);
        assert_eq!(cfg.max_body_bytes, 8 * 1024 * 1024);
        assert_eq!(cfg.max_header_bytes, 64 * 1024);
        assert_eq!(cfg.max_reply_bytes, 8 * 1024 * 1024);
        assert!(cfg.route_patterns.is_empty());
    }

    #[test]
    fn full_config_is_applied() {
        let cfg = parse_str(
            r#"{"listen_addr":"127.0.0.1:0","worker_threads":2,"queue_capacity":8,
                "max_inflight":9,"request_timeout_ms":1000,"lease_timeout_ms":20,
                "max_body_bytes":10,"max_header_bytes":20,"shutdown_timeout_ms":30,
                "max_reply_bytes":40,"route_patterns":["/echo/{id}","/a/{*rest}"],
                "unknown":true}"#,
        )
        .unwrap();
        assert_eq!(cfg.worker_threads, 2);
        assert_eq!(cfg.queue_capacity, 8);
        assert_eq!(cfg.max_inflight, 9);
        assert_eq!(cfg.route_patterns.len(), 2);
    }

    #[test]
    fn zero_means_default() {
        let cfg =
            parse_str(r#"{"listen_addr":"127.0.0.1:0","queue_capacity":0,"request_timeout_ms":0}"#)
                .unwrap();
        assert_eq!(cfg.queue_capacity, 1024);
        assert_eq!(cfg.request_timeout_ms, 30_000);
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for bad in [
            "not json",
            "[]",
            r#"{"listen_addr":""}"#,
            r#"{"listen_addr":"nope"}"#,
            r#"{"listen_addr":"127.0.0.1:1","queue_capacity":1.5}"#,
            r#"{"listen_addr":"127.0.0.1:1","worker_threads":true}"#,
            r#"{"listen_addr":"127.0.0.1:1","route_patterns":[1]}"#,
            r#"{"listen_addr":"127.0.0.1:1","route_patterns":["/a/{id}/{id}"]}"#,
            r#"{"listen_addr":"127.0.0.1:1","route_patterns":["/a/{id"]}"#,
            r#"{"listen_addr":"127.0.0.1:1","route_patterns":["/a/{*rest}/b"]}"#,
        ] {
            assert!(parse_str(bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn pattern_string_is_split_on_newlines() {
        let cfg = parse_str(r#"{"listen_addr":"127.0.0.1:0","route_patterns":"/a/{id}\n\n /b "}"#)
            .unwrap();
        assert_eq!(cfg.route_patterns, vec!["/a/{id}", "/b"]);
    }
}
