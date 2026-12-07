//! Query string parsing.
//!
//! Parsed with `form_urlencoded` (keys and values percent-decoded, `+` decoded
//! as space). Values are always arrays, repeated keys accumulate in first-seen
//! order and a key without `=` yields `[""]`, matching DESIGN §8.1.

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
