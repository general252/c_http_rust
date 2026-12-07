//! `request_id` normalization and in-flight uniqueness.
//!
//! An upstream `X-Request-Id` matching `[A-Za-z0-9._-]{1,63}` is reused. When it
//! collides with an in-flight id a random suffix is appended (the base is
//! truncated first if needed), which keeps the total length within 63 bytes.
//! Otherwise a UUIDv4 is generated.

use std::time::Instant;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use uuid::Uuid;

/// Maximum id length guaranteed by the library (buffer needs 65 bytes).
pub const ID_MAX_LEN: usize = 63;

pub fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= ID_MAX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Claim a unique id in the in-flight set.
pub fn normalize(ids: &DashMap<String, Instant>, requested: Option<&str>) -> String {
    if let Some(id) = requested.filter(|value| valid_request_id(value)) {
        if let Some(claimed) = claim(ids, id) {
            return claimed;
        }
    }

    for _ in 0..8 {
        let id = Uuid::new_v4().to_string();
        if let Entry::Vacant(slot) = ids.entry(id.clone()) {
            slot.insert(Instant::now());
            return id;
        }
    }

    // Practically unreachable; keep the length contract anyway.
    let id = format!("r-{}", &Uuid::new_v4().simple().to_string()[..16]);
    ids.insert(id.clone(), Instant::now());
    id
}

fn claim(ids: &DashMap<String, Instant>, base: &str) -> Option<String> {
    let mut attempt = 0u32;
    loop {
        let candidate = if attempt == 0 {
            base.to_string()
        } else {
            with_suffix(base, attempt)
        };
        match ids.entry(candidate.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(Instant::now());
                return Some(candidate);
            }
            Entry::Occupied(_) => {
                attempt += 1;
                if attempt > 8 {
                    return None;
                }
            }
        }
    }
}

fn with_suffix(base: &str, attempt: u32) -> String {
    let random = Uuid::new_v4().as_u128() as u32;
    let suffix = format!("-{:08x}", random ^ attempt);
    let max_base = ID_MAX_LEN.saturating_sub(suffix.len());
    let base = if base.len() > max_base {
        &base[..max_base]
    } else {
        base
    };
    format!("{base}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        assert!(valid_request_id("abc-1_2.3"));
        assert!(!valid_request_id(""));
        assert!(!valid_request_id("a/b"));
        assert!(!valid_request_id(&"a".repeat(64)));
    }

    #[test]
    fn reuses_valid_id_and_deduplicates() {
        let ids = DashMap::new();
        assert_eq!(normalize(&ids, Some("trace-1")), "trace-1");
        let second = normalize(&ids, Some("trace-1"));
        assert_ne!(second, "trace-1");
        assert!(second.starts_with("trace-1-"));
        assert!(second.len() <= ID_MAX_LEN);
    }

    #[test]
    fn long_base_is_truncated_before_suffix() {
        let ids = DashMap::new();
        let base = "a".repeat(63);
        assert_eq!(normalize(&ids, Some(&base)), base);
        let second = normalize(&ids, Some(&base));
        assert!(second.len() <= ID_MAX_LEN);
        assert!(second.ends_with(|c: char| c.is_ascii_hexdigit()));
    }

    #[test]
    fn invalid_header_falls_back_to_uuid() {
        let ids = DashMap::new();
        let id = normalize(&ids, Some("bad id with spaces"));
        assert_eq!(id.len(), 36);
    }
}
