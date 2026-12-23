//! HTTP client functions (http_client feature).
//!
//! This is the only module in the extension that performs network access: the
//! functions below send real HTTP requests through `ureq`. The feature is
//! deliberately not part of the default set. Enabling it gives every SQL
//! statement the ability to reach arbitrary hosts, which is dangerous with
//! untrusted SQL: a query could hit internal services (SSRF), exfiltrate data
//! or scan the local network. Do not enable `http_client` when SQL comes from
//! untrusted users.
//!
//! Scalar functions: http_get, http_get_status, http_head_status, http_post,
//! http_post_json, http_get_json, http_content_type, http_final_url,
//! http_url_ok, http_get_timeout.
//!
//! Only `http` and `https` URLs with a host are accepted; anything else yields
//! NULL without touching the network (http_url_ok reports 0/1 instead). The
//! default timeout is 10 seconds; http_get_timeout overrides it per call and
//! the value is clamped to 100..60000 ms. Response bodies are capped at
//! 16 MiB.
//!
//! Transport failures, invalid URLs and oversized bodies yield NULL. The body
//! and metadata helpers also yield NULL for HTTP error statuses (4xx/5xx).
//! The status helpers are different: http_get_status and http_head_status
//! return the numeric status code even for 4xx/5xx responses, and NULL only
//! when the exchange itself failed (DNS, connection, TLS, timeout, ...).

use crate::util::{flags, int, s};
use std::time::Duration;
use ureq::{Agent, ResponseExt};

/// Default request timeout in milliseconds (10 seconds).
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Smallest timeout accepted from SQL (100 ms).
const MIN_TIMEOUT_MS: i64 = 100;
/// Largest timeout accepted from SQL (60 seconds).
const MAX_TIMEOUT_MS: i64 = 60_000;
/// Maximum response body size read per call (16 MiB).
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// Registers every HTTP client function on the connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("http_get", 1, flags(), |ctx| {
        Ok(http_get(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_get_status", 1, flags(), |ctx| {
        Ok(http_get_status(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_head_status", 1, flags(), |ctx| {
        Ok(http_head_status(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_post", 2, flags(), |ctx| {
        Ok(http_post(
            &s(ctx, 0)?,
            &s(ctx, 1)?,
            None,
            DEFAULT_TIMEOUT_MS,
        ))
    })?;
    db.create_scalar_function("http_post_json", 2, flags(), |ctx| {
        Ok(http_post(
            &s(ctx, 0)?,
            &s(ctx, 1)?,
            Some("application/json"),
            DEFAULT_TIMEOUT_MS,
        ))
    })?;
    db.create_scalar_function("http_get_json", 1, flags(), |ctx| {
        Ok(http_get_json(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_content_type", 1, flags(), |ctx| {
        Ok(http_content_type(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_final_url", 1, flags(), |ctx| {
        Ok(http_final_url(&s(ctx, 0)?, DEFAULT_TIMEOUT_MS))
    })?;
    db.create_scalar_function("http_url_ok", 1, flags(), |ctx| {
        Ok(i64::from(url_ok(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("http_get_timeout", 2, flags(), |ctx| {
        Ok(http_get(&s(ctx, 0)?, clamp_timeout(int(ctx, 1)?)))
    })?;
    Ok(())
}

/// Builds an agent with a total timeout. When `status_as_error` is false,
/// 4xx/5xx responses are returned instead of being turned into errors.
fn agent(timeout_ms: u64, status_as_error: bool) -> Agent {
    Agent::config_builder()
        .timeout_global(Some(Duration::from_millis(timeout_ms)))
        .http_status_as_error(status_as_error)
        .build()
        .into()
}

/// Clamps a SQL-provided timeout to the supported range.
fn clamp_timeout(value: i64) -> u64 {
    value.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS) as u64
}

/// Whether `url` is an absolute http/https URL with a non-empty host.
fn url_ok(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        return false;
    }
    let host_port = match authority.rsplit_once('@') {
        Some((_, host_port)) => host_port,
        None => authority,
    };
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.split_once(']') {
            Some((host, _)) => host,
            None => "",
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((host, _)) => host,
            None => host_port,
        }
    };
    !host.is_empty()
}

/// GET a URL and return the response body, or NULL on any failure.
fn http_get(url: &str, timeout_ms: u64) -> Option<String> {
    if !url_ok(url) {
        return None;
    }
    let mut response = agent(timeout_ms, true).get(url.trim()).call().ok()?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .ok()
}

/// GET a URL and return the HTTP status code, or NULL when the exchange
/// failed. 4xx/5xx responses are reported as numbers.
fn http_get_status(url: &str, timeout_ms: u64) -> Option<i64> {
    if !url_ok(url) {
        return None;
    }
    let response = agent(timeout_ms, false).get(url.trim()).call().ok()?;
    Some(i64::from(response.status().as_u16()))
}

/// HEAD a URL and return the HTTP status code, or NULL when the exchange
/// failed. 4xx/5xx responses are reported as numbers.
fn http_head_status(url: &str, timeout_ms: u64) -> Option<i64> {
    if !url_ok(url) {
        return None;
    }
    let response = agent(timeout_ms, false).head(url.trim()).call().ok()?;
    Some(i64::from(response.status().as_u16()))
}

/// POST `body` to a URL and return the response body, or NULL on failure.
/// `content_type` adds a Content-Type header when set.
fn http_post(url: &str, body: &str, content_type: Option<&str>, timeout_ms: u64) -> Option<String> {
    if !url_ok(url) {
        return None;
    }
    let request = agent(timeout_ms, true).post(url.trim());
    let request = match content_type {
        Some(value) => request.header("Content-Type", value),
        None => request,
    };
    let mut response = request.send(body).ok()?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .ok()
}

/// GET a URL and return its body only when the body is valid JSON.
fn http_get_json(url: &str, timeout_ms: u64) -> Option<String> {
    let body = http_get(url, timeout_ms)?;
    if is_valid_json(&body) {
        Some(body)
    } else {
        None
    }
}

/// GET a URL and return its Content-Type header, or NULL when absent.
fn http_content_type(url: &str, timeout_ms: u64) -> Option<String> {
    if !url_ok(url) {
        return None;
    }
    let response = agent(timeout_ms, true).get(url.trim()).call().ok()?;
    response
        .headers()
        .get("content-type")?
        .to_str()
        .ok()
        .map(str::to_string)
}

/// GET a URL and return the final URL after redirects.
fn http_final_url(url: &str, timeout_ms: u64) -> Option<String> {
    if !url_ok(url) {
        return None;
    }
    let response = agent(timeout_ms, true).get(url.trim()).call().ok()?;
    Some(response.get_uri().to_string())
}

// ---------------------------------------------------------------------------
// Minimal JSON syntax validator (RFC 8259), used by http_get_json.
// ---------------------------------------------------------------------------

/// Maximum nesting depth accepted by the JSON validator.
const JSON_MAX_DEPTH: usize = 128;

/// Whether `text` is a single valid JSON value (whitespace around it is
/// allowed). This checks syntax only; it does not build a value tree.
fn is_valid_json(text: &str) -> bool {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    if !parser.value(0) {
        return false;
    }
    parser.skip_ws();
    parser.pos == parser.bytes.len()
}

/// Recursive-descent state for [`is_valid_json`].
struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl JsonParser<'_> {
    fn skip_ws(&mut self) {
        while matches!(
            self.bytes.get(self.pos).copied(),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> bool {
        if depth > JSON_MAX_DEPTH {
            return false;
        }
        self.skip_ws();
        match self.bytes.get(self.pos).copied() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => false,
        }
    }

    fn literal(&mut self, literal: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            true
        } else {
            false
        }
    }

    fn object(&mut self, depth: usize) -> bool {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(b'}') {
            self.pos += 1;
            return true;
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos).copied() != Some(b'"') || !self.string() {
                return false;
            }
            self.skip_ws();
            if self.bytes.get(self.pos).copied() != Some(b':') {
                return false;
            }
            self.pos += 1;
            if !self.value(depth + 1) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn array(&mut self, depth: usize) -> bool {
        self.pos += 1; // '['
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(b']') {
            self.pos += 1;
            return true;
        }
        loop {
            if !self.value(depth + 1) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn string(&mut self) -> bool {
        self.pos += 1; // opening quote
        while let Some(&byte) = self.bytes.get(self.pos) {
            match byte {
                b'"' => {
                    self.pos += 1;
                    return true;
                }
                b'\\' => {
                    self.pos += 1;
                    match self.bytes.get(self.pos).copied() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            self.pos += 1
                        }
                        Some(b'u') => {
                            self.pos += 1;
                            for _ in 0..4 {
                                match self.bytes.get(self.pos).copied() {
                                    Some(hex) if hex.is_ascii_hexdigit() => self.pos += 1,
                                    _ => return false,
                                }
                            }
                        }
                        _ => return false,
                    }
                }
                0x00..=0x1f => return false,
                _ => self.pos += 1,
            }
        }
        false
    }

    fn number(&mut self) -> bool {
        if self.bytes.get(self.pos).copied() == Some(b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos).copied() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.bytes.get(self.pos).copied(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.bytes.get(self.pos).copied() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos).copied(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.bytes.get(self.pos).copied(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos).copied(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos).copied(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos).copied(), Some(b'0'..=b'9')) {
                return false;
            }
            while matches!(self.bytes.get(self.pos).copied(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{is_valid_json, register};
    use rusqlite::Connection;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn query_text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn query_int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Reads one request (headers and any announced body) from `stream`.
    fn read_request(stream: &mut TcpStream) {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        }
        let headers = String::from_utf8_lossy(&request).to_ascii_lowercase();
        let declared = headers
            .split("\r\n")
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
            .unwrap_or(request.len());
        let mut remaining = declared.saturating_sub(request.len() - header_end);
        while remaining > 0 {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => remaining = remaining.saturating_sub(n),
            }
        }
    }

    /// Starts a loopback HTTP server that answers `requests` connections with
    /// the same status, content type and body.
    fn serve(
        status: &'static str,
        content_type: &'static str,
        body: &'static str,
        requests: usize,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local address");
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                read_request(&mut stream);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        addr
    }

    /// Starts a loopback server that redirects once and then serves `body`.
    fn serve_redirect(body: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("read local address");
        std::thread::spawn(move || {
            let responses = [
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            ];
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                read_request(&mut stream);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        addr
    }

    #[test]
    fn local_server_serves_get_and_timeout_variant() -> rusqlite::Result<()> {
        let addr = serve("200 OK", "text/plain", "hello from loopback", 2);
        let db = setup()?;
        assert_eq!(
            query_text(&db, &format!("select http_get('http://{addr}/hello')"))?,
            Some("hello from loopback".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                &format!("select http_get_timeout('http://{addr}/hello', 5000)")
            )?,
            Some("hello from loopback".to_string())
        );
        Ok(())
    }

    #[test]
    fn local_server_serves_post_variants() -> rusqlite::Result<()> {
        let addr = serve("200 OK", "text/plain", "accepted", 2);
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                &format!("select http_post('http://{addr}/submit', 'payload')")
            )?,
            Some("accepted".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                &format!("select http_post_json('http://{addr}/submit', '[1,2,3]')")
            )?,
            Some("accepted".to_string())
        );
        Ok(())
    }

    #[test]
    fn status_helpers_report_codes_and_headers() -> rusqlite::Result<()> {
        let addr = serve("404 Not Found", "text/plain", "missing", 3);
        let db = setup()?;
        assert_eq!(
            query_int(&db, &format!("select http_get_status('http://{addr}/x')"))?,
            Some(404)
        );
        assert_eq!(
            query_int(&db, &format!("select http_head_status('http://{addr}/x')"))?,
            Some(404)
        );
        // Body helpers treat 4xx/5xx as errors and yield NULL.
        assert_eq!(
            query_text(&db, &format!("select http_get('http://{addr}/x')"))?,
            None
        );
        let addr = serve("200 OK", "application/json", "{}", 1);
        assert_eq!(
            query_text(&db, &format!("select http_content_type('http://{addr}/')"))?,
            Some("application/json".to_string())
        );
        Ok(())
    }

    #[test]
    fn redirects_are_followed_and_reported() -> rusqlite::Result<()> {
        let addr = serve_redirect("arrived");
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                &format!("select http_final_url('http://{addr}/start')")
            )?,
            Some(format!("http://{addr}/final"))
        );
        Ok(())
    }

    #[test]
    fn json_bodies_are_validated() -> rusqlite::Result<()> {
        let addr = serve("200 OK", "application/json", "{\"ok\":true}", 1);
        let db = setup()?;
        assert_eq!(
            query_text(&db, &format!("select http_get_json('http://{addr}/')"))?,
            Some("{\"ok\":true}".to_string())
        );
        let addr = serve("200 OK", "text/plain", "not json", 1);
        assert_eq!(
            query_text(&db, &format!("select http_get_json('http://{addr}/')"))?,
            None
        );
        Ok(())
    }

    #[test]
    fn invalid_urls_yield_null() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(query_text(&db, "select http_get('not a url')")?, None);
        assert_eq!(
            query_text(&db, "select http_get('ftp://example.com/x')")?,
            None
        );
        assert_eq!(
            query_int(&db, "select http_get_status('file:///etc/passwd')")?,
            None
        );
        assert_eq!(query_text(&db, "select http_head_status('')")?, None);
        assert_eq!(
            query_int(&db, "select http_url_ok('https://example.com/x')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select http_url_ok('example.com/x')")?,
            Some(0)
        );
        assert_eq!(query_int(&db, "select http_url_ok('http:///x')")?, Some(0));
        assert_eq!(
            query_int(&db, "select http_url_ok('http://[::1]/')")?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn json_validation_is_strict() {
        assert!(is_valid_json("{\"a\":[1,2,true,null,\"x\"]}"));
        assert!(is_valid_json("[]"));
        assert!(is_valid_json(" 3.14e-2 "));
        assert!(!is_valid_json(""));
        assert!(!is_valid_json("{a:1}"));
        assert!(!is_valid_json("[1,]"));
        assert!(!is_valid_json("\"unterminated"));
    }

    #[test]
    #[ignore = "requires network access"]
    fn https_get_against_a_public_host() -> rusqlite::Result<()> {
        let db = setup()?;
        assert!(query_text(&db, "select http_get('https://example.com/')")?.is_some());
        Ok(())
    }
}
