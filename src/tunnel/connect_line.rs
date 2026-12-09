//! Strict parser for the first line of an inbound yamux stream:
//! `CONNECT tcp://host:port\r\n`.

use std::net::IpAddr;

const PREFIX: &[u8] = b"CONNECT tcp://";

/// A validated CONNECT target extracted from the first line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectTarget {
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    TooLong,
    BadTerminator,
    BadPrefix,
    BadAuthority,
    BadHost,
    BadPort,
}

impl ParseError {
    pub fn as_str(self) -> &'static str {
        match self {
            ParseError::TooLong => "line too long",
            ParseError::BadTerminator => "missing or malformed CRLF terminator",
            ParseError::BadPrefix => "line must start with 'CONNECT tcp://'",
            ParseError::BadAuthority => "invalid authority",
            ParseError::BadHost => "invalid host",
            ParseError::BadPort => "invalid port",
        }
    }
}

/// Parse a complete first line including its trailing `\r\n`.
///
/// `max_bytes` counts the terminator as well. Only `CONNECT tcp://host:port` is
/// accepted: no path, query, fragment, userinfo, whitespace or extra headers.
pub fn parse(line: &[u8], max_bytes: usize) -> Result<ConnectTarget, ParseError> {
    if line.len() > max_bytes {
        return Err(ParseError::TooLong);
    }
    if line.len() < PREFIX.len() + 2 + 1 || !line.ends_with(b"\r\n") {
        return Err(ParseError::BadTerminator);
    }
    let body = &line[..line.len() - 2];
    if body.contains(&b'\n') || body.contains(&b'\r') {
        return Err(ParseError::BadTerminator);
    }
    if !body.starts_with(PREFIX) {
        return Err(ParseError::BadPrefix);
    }

    let authority = &body[PREFIX.len()..];
    if authority.is_empty() {
        return Err(ParseError::BadAuthority);
    }
    let authority = std::str::from_utf8(authority).map_err(|_| ParseError::BadAuthority)?;

    let (host, port_text) = split_authority(authority)?;
    let bracketed_ipv6 = authority.starts_with('[');
    if host.is_empty() || host.len() > 255 || (!bracketed_ipv6 && !valid_host(host)) {
        return Err(ParseError::BadHost);
    }
    if port_text.is_empty() || !port_text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ParseError::BadPort);
    }
    let port: u16 = port_text.parse().map_err(|_| ParseError::BadPort)?;

    Ok(ConnectTarget {
        host: host.to_string(),
        port,
    })
}

fn split_authority(authority: &str) -> Result<(&str, &str), ParseError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or(ParseError::BadAuthority)?;
        let host = &rest[..close];
        if host.is_empty()
            || !host
                .parse::<IpAddr>()
                .map(|ip| ip.is_ipv6())
                .unwrap_or(false)
        {
            return Err(ParseError::BadHost);
        }
        let tail = &rest[close + 1..];
        let port = tail.strip_prefix(':').ok_or(ParseError::BadAuthority)?;
        return Ok((host, port));
    }

    let (host, port) = authority.rsplit_once(':').ok_or(ParseError::BadAuthority)?;
    Ok((host, port))
}

fn valid_host(host: &str) -> bool {
    host.bytes().all(|byte| {
        byte.is_ascii_graphic()
            && !matches!(
                byte,
                b'/' | b'?' | b'#' | b'@' | b'\\' | b'[' | b']' | b':' | b' ' | b'\t'
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(line: &str) -> ConnectTarget {
        parse(line.as_bytes(), 1024).unwrap()
    }

    #[test]
    fn parses_simple_target() {
        assert_eq!(
            parse_ok("CONNECT tcp://example.com:8080\r\n"),
            ConnectTarget {
                host: "example.com".to_string(),
                port: 8080
            }
        );
    }

    #[test]
    fn parses_port_zero_and_ipv4() {
        assert_eq!(
            parse_ok("CONNECT tcp://anything:0\r\n"),
            ConnectTarget {
                host: "anything".to_string(),
                port: 0
            }
        );
        assert_eq!(
            parse_ok("CONNECT tcp://127.0.0.1:80\r\n"),
            ConnectTarget {
                host: "127.0.0.1".to_string(),
                port: 80
            }
        );
    }

    #[test]
    fn parses_bracketed_ipv6() {
        assert_eq!(
            parse_ok("CONNECT tcp://[::1]:443\r\n"),
            ConnectTarget {
                host: "::1".to_string(),
                port: 443
            }
        );
    }

    #[test]
    fn rejects_bad_lines() {
        for bad in [
            "CONNECT tcp://example.com:80\n",
            "CONNECT tcp://example.com:80",
            "CONNECT tcp://example.com:80\r\r\n",
            "CONNECT tcp://example.com:80/path\r\n",
            "CONNECT TCP://example.com:80\r\n",
            "CONNECT  tcp://example.com:80\r\n",
            "connect tcp://example.com:80\r\n",
            "CONNECT tcp://:80\r\n",
            "CONNECT tcp://example.com:\r\n",
            "CONNECT tcp://example.com:65536\r\n",
            "CONNECT tcp://example.com:abc\r\n",
            "CONNECT tcp://user@example.com:80\r\n",
            "CONNECT tcp://[::1\r\n",
            "CONNECT tcp://[::1]80\r\n",
            "CONNECT tcp://::1:80\r\n",
        ] {
            assert!(
                parse(bad.as_bytes(), 1024).is_err(),
                "should reject: {bad:?}"
            );
        }
    }

    #[test]
    fn enforces_max_bytes() {
        let line = "CONNECT tcp://example.com:80\r\n";
        assert_eq!(
            parse(line.as_bytes(), line.len()),
            Ok(ConnectTarget {
                host: "example.com".to_string(),
                port: 80,
            })
        );
        assert_eq!(
            parse(line.as_bytes(), line.len() - 1),
            Err(ParseError::TooLong)
        );
    }
}
