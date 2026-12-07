//! Compilation of `route_patterns` into a matcher and extraction of path
//! parameters.
//!
//! Matching is performed once, before the request is enqueued, on the **raw
//! (undecoded) path**, so `%2F` never changes segment boundaries. Static
//! segments win over parameters (matchit semantics); captured values are
//! percent-decoded afterwards. A miss does not change delivery behaviour: the
//! request is still enqueued with `matched_route = null`.

pub struct Routes {
    router: matchit::Router<usize>,
    patterns: Vec<String>,
}

impl Routes {
    /// Compile all patterns; any syntax error rejects the whole configuration.
    pub fn compile(patterns: Vec<String>) -> Result<Self, String> {
        let mut router = matchit::Router::new();
        for (index, pattern) in patterns.iter().enumerate() {
            router
                .insert(pattern.as_str(), index)
                .map_err(|e| format!("route pattern '{pattern}' is invalid: {e}"))?;
        }
        Ok(Self { router, patterns })
    }

    /// Return the matched pattern text and decoded parameters.
    pub fn matches(&self, path: &str) -> Option<(String, Vec<(String, String)>)> {
        let matched = self.router.at(path).ok()?;
        let pattern = self.patterns.get(*matched.value)?.clone();
        let params = matched
            .params
            .iter()
            .map(|(name, value)| (name.to_string(), percent_decode(value)))
            .collect();
        Some((pattern, params))
    }
}

/// Percent-decode a path segment without treating `+` as a space. Invalid `%`
/// sequences keep their literal bytes; non-UTF-8 output is replaced lossily.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_beats_parameter() {
        let routes = Routes::compile(vec!["/users/{id}".into(), "/users/me".into()]).unwrap();
        assert_eq!(routes.matches("/users/me").unwrap().0, "/users/me");
        let (pattern, params) = routes.matches("/users/42").unwrap();
        assert_eq!(pattern, "/users/{id}");
        assert_eq!(params, vec![("id".to_string(), "42".to_string())]);
    }

    #[test]
    fn encoded_slash_does_not_split_segments() {
        let routes = Routes::compile(vec!["/files/{name}".into()]).unwrap();
        let (_, params) = routes.matches("/files/a%2Fb").unwrap();
        assert_eq!(params[0].1, "a/b");
    }

    #[test]
    fn catch_all_captures_rest() {
        let routes = Routes::compile(vec!["/static/{*rest}".into()]).unwrap();
        let (_, params) = routes.matches("/static/a/b/c").unwrap();
        assert_eq!(params[0], ("rest".to_string(), "a/b/c".to_string()));
    }

    #[test]
    fn miss_returns_none() {
        let routes = Routes::compile(vec!["/echo/{id}".into()]).unwrap();
        assert!(routes.matches("/other/42").is_none());
    }

    #[test]
    fn invalid_sequences_are_kept_literally() {
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
        assert_eq!(percent_decode("%E4%B8%AD"), "中");
    }
}
