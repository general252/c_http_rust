//! 将 `route_patterns` 编译为匹配器，
//! 并提取路径参数。
//!
//! 匹配在请求入队之前执行一次，且基于**原始（未解码）路径**，
//! 因此 `%2F` 永远不会改变路径段的边界。静态段优先于参数
//! （matchit 语义）；捕获的值随后进行百分号解码。
//! 未匹配不会改变投递行为：请求仍会入队，
//! 其中 `matched_route = null`。

pub struct Routes {
    router: matchit::Router<usize>,
    patterns: Vec<String>,
}

impl Routes {
    /// 编译所有模式；任何语法错误都会拒绝整个配置。
    pub fn compile(patterns: Vec<String>) -> Result<Self, String> {
        let mut router = matchit::Router::new();
        for (index, pattern) in patterns.iter().enumerate() {
            router
                .insert(pattern.as_str(), index)
                .map_err(|e| format!("route pattern '{pattern}' is invalid: {e}"))?;
        }
        Ok(Self { router, patterns })
    }

    /// 返回匹配到的模式文本和解码后的参数。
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

/// 对路径段进行百分号解码，但不将 `+` 视为空格。无效的 `%`
/// 序列保留其字面字节；非 UTF-8 输出会被有损替换。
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
