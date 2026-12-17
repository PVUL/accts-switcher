//! Minimal HTTP over `curl`, for the ChatGPT (openai-codex) flows.
//!
//! The crate already shells out to `curl` for Claude usage rather than pulling
//! in a TLS stack; this keeps that approach but feeds the request to curl as a
//! **config on stdin** (`--config -`) instead of argv. OAuth flows carry refresh
//! tokens and authorization codes, and on a shared machine (the box) argv is
//! visible to every user via `ps` — stdin is not.

use std::io::Write;
use std::process::{Command, Stdio};

/// A completed HTTP exchange. Transport failures (DNS, timeout, curl missing)
/// are `None` at the call site instead.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// Send a request. `body`, when present, is sent verbatim; set the matching
/// `Content-Type` in `headers`.
pub fn send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout_secs: u32,
) -> Option<Response> {
    let config = build_config(method, url, headers, body, timeout_secs);
    let mut child = Command::new("curl")
        .args(["-sS", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(config.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_output(&out.stdout)
}

/// POST an `application/x-www-form-urlencoded` body.
pub fn post_form(url: &str, fields: &[(&str, &str)], timeout_secs: u32) -> Option<Response> {
    let body = fields
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    send(
        "POST",
        url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
        timeout_secs,
    )
}

/// POST a JSON body.
pub fn post_json(url: &str, body: &serde_json::Value, timeout_secs: u32) -> Option<Response> {
    send(
        "POST",
        url,
        &[("Content-Type", "application/json")],
        Some(&body.to_string()),
        timeout_secs,
    )
}

/// The status code rides on a final line appended by `write-out`.
const STATUS_MARKER: &str = "\n__ACCTS_HTTP_STATUS__:";

fn build_config(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout_secs: u32,
) -> String {
    let mut c = String::new();
    c.push_str(&format!("url = {}\n", quote(url)));
    c.push_str(&format!("request = {}\n", quote(method)));
    c.push_str(&format!("max-time = {timeout_secs}\n"));
    for (k, v) in headers {
        c.push_str(&format!("header = {}\n", quote(&format!("{k}: {v}"))));
    }
    if let Some(b) = body {
        // `data-binary` would treat a leading '@' as a filename; `data-raw`
        // sends the value literally.
        c.push_str(&format!("data-raw = {}\n", quote(b)));
    }
    c.push_str(&format!("write-out = {}\n", quote(&format!("{STATUS_MARKER}%{{http_code}}"))));
    c
}

/// Quote a value for a curl config file: double quotes, with `\` `"` and
/// control characters escaped (curl understands `\\ \" \t \n \r \v`).
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse_output(stdout: &[u8]) -> Option<Response> {
    let text = String::from_utf8_lossy(stdout);
    let idx = text.rfind(STATUS_MARKER)?;
    let status = text[idx + STATUS_MARKER.len()..].trim().parse().ok()?;
    Some(Response {
        status,
        body: stdout[..idx].to_vec(),
    })
}

/// Percent-encode for a query string or form body (RFC 3986 unreserved kept).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decode a percent-encoded query value (`+` is a space).
pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `a=1&b=2` into pairs (decoded).
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(p), String::new()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_quotes_and_escapes() {
        let c = build_config("POST", "https://x/y", &[("A", "b\"c")], Some("k=v\\w"), 5);
        assert!(c.contains("url = \"https://x/y\"\n"));
        assert!(c.contains("header = \"A: b\\\"c\"\n"));
        assert!(c.contains("data-raw = \"k=v\\\\w\"\n"));
        assert!(c.contains("max-time = 5\n"));
    }

    #[test]
    fn parses_status_off_the_tail() {
        let r = parse_output(b"{\"a\":1}\n__ACCTS_HTTP_STATUS__:201").unwrap();
        assert_eq!(r.status, 201);
        assert_eq!(r.body, b"{\"a\":1}");
        assert!(r.ok());
        assert!(parse_output(b"no marker").is_none());
    }

    #[test]
    fn url_round_trip() {
        let s = "a b&c=d/é~";
        assert_eq!(url_decode(&url_encode(s)), s);
        assert_eq!(url_encode("openid profile"), "openid%20profile");
        assert_eq!(url_decode("a+b%2Fc"), "a b/c");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(
            parse_query("code=abc%3D&state=xyz"),
            vec![("code".into(), "abc=".into()), ("state".into(), "xyz".into())]
        );
    }
}
