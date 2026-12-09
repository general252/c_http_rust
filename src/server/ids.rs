//! `request_id` 规范化及 in-flight 唯一性。
//!
//! 匹配 `[A-Za-z0-9._-]{1,63}` 的上游 `X-Request-Id` 会被复用。
//! 当它与某个 in-flight id 冲突时，会追加一个随机后缀（必要时先截断基础部分），
//! 从而使总长度保持在 63 字节以内。
//! 否则会生成一个 UUIDv4。

use std::time::Instant;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use uuid::Uuid;

/// 库保证的最大 id 长度（缓冲区需要 65 字节）。
pub const ID_MAX_LEN: usize = 63;

pub fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= ID_MAX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// 在 in-flight 集合中占用一个唯一的 id。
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

    // 实际上不可达；但仍需遵守长度约定。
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
