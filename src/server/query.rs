//! Query string 解析。
//!
//! 使用 `form_urlencoded` 解析（键和值都进行百分号解码，`+` 解码
//! 为空格）。值始终是数组，重复的键按首次出现的顺序累积，
//! 没有 `=` 的键产生 `[""]`，与 DESIGN §8.1 一致。

use std::collections::HashMap;

pub fn parse_query(query: &str) -> Vec<(String, Vec<String>)> {
    if query.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        let key = key.into_owned();
        let value = value.into_owned();
        match index.get(&key) {
            Some(&position) => out[position].1.push(value),
            None => {
                index.insert(key.clone(), out.len());
                out.push((key, vec![value]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_keys_are_accumulated() {
        assert_eq!(
            parse_query("page=2&tag=a&tag=b"),
            vec![
                ("page".to_string(), vec!["2".to_string()]),
                ("tag".to_string(), vec!["a".to_string(), "b".to_string()]),
            ]
        );
    }

    #[test]
    fn plus_and_percent_are_decoded() {
        assert_eq!(
            parse_query("msg=a+b%21"),
            vec![("msg".to_string(), vec!["a b!".to_string()])]
        );
    }

    #[test]
    fn valueless_key_is_empty_string() {
        assert_eq!(
            parse_query("flag"),
            vec![("flag".to_string(), vec![String::new()])]
        );
    }

    #[test]
    fn empty_query_is_empty() {
        assert!(parse_query("").is_empty());
    }
}
