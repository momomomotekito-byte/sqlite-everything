//! Network and URL helpers (net_extra feature).
//!
//! Scalar functions: mac_normalize, url_host, url_port, url_path, url_query,
//! url_fragment, url_strip_fragment, query_get, url_origin, url_scheme,
//! url_normalize, url_is_absolute, url_is_relative, url_join, host_is_localhost.
//!
//! URLs are parsed locally following RFC 3986. Malformed input yields NULL
//! instead of an error, so the functions are safe to apply to arbitrary
//! columns. Hosts are returned lowercased, percent-encoding is normalized and
//! IPv6 hosts are returned without their surrounding brackets (url_origin and
//! url_join add the brackets back). Parsing is zero-copy: components stay
//! slices of the input and only normalized or reassembled parts allocate.

use crate::util::{flags, s};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::net::IpAddr;

/// Register every network helper on the connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("mac_normalize", 1, flags(), |ctx| {
        Ok(mac_normalize(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("url_host", 1, flags(), |ctx| Ok(url_host(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_port", 1, flags(), |ctx| Ok(url_port(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_path", 1, flags(), |ctx| Ok(url_path(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_query", 1, flags(), |ctx| Ok(url_query(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_fragment", 1, flags(), |ctx| {
        Ok(url_fragment(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("url_strip_fragment", 1, flags(), |ctx| {
        Ok(url_strip_fragment(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("query_get", 2, flags(), |ctx| {
        Ok(query_get(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("url_origin", 1, flags(), |ctx| Ok(url_origin(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_scheme", 1, flags(), |ctx| Ok(url_scheme(&s(ctx, 0)?)))?;
    db.create_scalar_function("url_normalize", 1, flags(), |ctx| {
        Ok(url_normalize(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("url_is_absolute", 1, flags(), |ctx| {
        Ok(i64::from(url_is_absolute(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("url_is_relative", 1, flags(), |ctx| {
        Ok(i64::from(url_is_relative(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("url_join", 2, flags(), |ctx| {
        Ok(url_join(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("host_is_localhost", 1, flags(), |ctx| {
        Ok(i64::from(host_is_localhost(&s(ctx, 0)?)))
    })?;
    Ok(())
}

/// Normalizes a MAC address to uppercase colon-separated octets.
///
/// Accepts colon, hyphen or space separated pairs ("aa:bb:cc:dd:ee:ff"),
/// Cisco dotted quads ("aabb.ccdd.eeff") and 12 plain hex digits. Anything
/// that is not exactly six octets yields NULL.
fn mac_normalize(value: &str) -> Option<String> {
    let value = value.trim();
    let dotted = value.contains('.');
    let separated = value.contains(':') || value.contains('-') || value.contains(' ');
    let (count, width) = if dotted {
        (3, 4)
    } else if separated {
        (6, 2)
    } else {
        (1, 12)
    };
    // One split predicate for all three forms: dotted quads, pair
    // separators, or a single 12-digit group (no separator matches).
    let mode = if dotted {
        0
    } else if separated {
        1
    } else {
        2
    };
    let separator = move |c: char| match mode {
        0 => c == '.',
        1 => c == ':' || c == '-' || c == ' ',
        _ => false,
    };
    let mut out = String::with_capacity(17);
    let mut groups = 0;
    for group in value.split(separator) {
        groups += 1;
        if group.len() != width || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        for pair in group.as_bytes().chunks(2) {
            if let [a, b] = pair {
                if !out.is_empty() {
                    out.push(':');
                }
                out.push((*a as char).to_ascii_uppercase());
                out.push((*b as char).to_ascii_uppercase());
            }
        }
    }
    if groups != count {
        return None;
    }
    Some(out)
}

/// Host part of a URL, lowercased, or NULL when there is none.
fn url_host(value: &str) -> Option<String> {
    let uri = parse_uri(value, true)?;
    uri.authority.map(|authority| authority.host.into_owned())
}

/// Port of a URL: the explicit one when present, otherwise the scheme default
/// (80 for http, 443 for https). NULL for other schemes or invalid input.
fn url_port(value: &str) -> Option<i64> {
    let uri = parse_uri(value, true)?;
    let authority = uri.authority?;
    if let Some(port) = authority.port {
        return Some(i64::from(port));
    }
    default_port(uri.scheme.as_deref()?).map(i64::from)
}

/// Path of a URL ("/" when an authority is present but the path is empty).
fn url_path(value: &str) -> Option<String> {
    let uri = parse_uri(value, true)?;
    if uri.path.is_empty() && uri.authority.is_some() {
        Some("/".to_string())
    } else {
        Some(uri.path.into_owned())
    }
}

/// Query string without the leading "?", or an empty string when absent.
fn url_query(value: &str) -> Option<String> {
    Some(
        parse_uri(value, true)?
            .query
            .unwrap_or_default()
            .to_string(),
    )
}

/// Fragment without the leading "#", or an empty string when absent.
fn url_fragment(value: &str) -> Option<String> {
    Some(
        parse_uri(value, true)?
            .fragment
            .unwrap_or_default()
            .to_string(),
    )
}

/// The reference with its fragment (and the "#") removed.
fn url_strip_fragment(value: &str) -> Option<String> {
    let text = value.trim();
    let uri = parse_uri(text, true)?;
    Some(match uri.fragment {
        // The fragment is a suffix of the trimmed input, so its length
        // locates the "#" without scanning the text a second time.
        Some(fragment) => text[..text.len() - fragment.len() - 1].to_string(),
        None => text.to_string(),
    })
}

/// Value of the first `key` in the query string, percent-decoded ("+" means a
/// space). NULL when the URL is invalid or the key is absent. `key` is the
/// decoded form: "a b" matches both "a%20b" and "a+b".
fn query_get(value: &str, key: &str) -> Option<String> {
    let query = parse_uri(value, true)?.query?;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        // Without escapes the decoded key is the raw key, so skip the
        // allocation in the common case.
        if raw_key == key
            || (raw_key.bytes().any(|b| b == b'%' || b == b'+') && percent_decode(raw_key) == key)
        {
            return Some(percent_decode(raw_value));
        }
    }
    None
}

/// Origin of a URL: scheme, host and non-default port. NULL without a scheme
/// or a host. Userinfo is dropped.
fn url_origin(value: &str) -> Option<String> {
    let uri = parse_uri(value, true)?;
    let scheme = uri.scheme.as_deref()?;
    let authority = uri.authority.as_ref()?;
    let default = default_port(scheme);
    let port = authority.port.filter(|&port| Some(port) != default);
    let mut capacity = scheme.len() + 3 + authority.host.len();
    if authority.host.contains(':') {
        capacity += 2;
    }
    if port.is_some() {
        capacity += 6;
    }
    let mut out = String::with_capacity(capacity);
    out.push_str(scheme);
    out.push_str("://");
    push_host(&mut out, &authority.host);
    if let Some(port) = port {
        out.push(':');
        let _ = write!(out, "{port}");
    }
    Some(out)
}

/// Scheme of a URL, lowercased, or NULL when the reference has none.
fn url_scheme(value: &str) -> Option<String> {
    Some(parse_uri(value, true)?.scheme?.into_owned())
}

/// RFC 3986 syntax-based normalization: lowercased scheme and host,
/// normalized percent-encoding in the host, default port removed, dot
/// segments resolved, and an empty authority path turned into "/".
fn url_normalize(value: &str) -> Option<String> {
    let mut uri = parse_uri(value, true)?;
    let default = uri.scheme.as_deref().and_then(default_port);
    if let Some(authority) = uri.authority.as_mut() {
        if authority.port == default {
            authority.port = None;
        }
    }
    if uri
        .path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        uri.path = Cow::Owned(remove_dot_segments(&uri.path));
    }
    if uri.authority.is_some() && uri.path.is_empty() {
        uri.path.to_mut().push('/');
    }
    Some(serialize(&uri))
}

/// Whether the reference has a scheme ("https://..." yes, "/x" no).
fn url_is_absolute(value: &str) -> bool {
    parse_uri(value, false)
        .map(|uri| uri.scheme.is_some())
        .unwrap_or(false)
}

/// Whether the reference is relative, i.e. has no scheme ("/x", "//host/x"
/// and "a/b" yes; "https://..." no). Invalid input is reported as false.
fn url_is_relative(value: &str) -> bool {
    parse_uri(value, false)
        .map(|uri| uri.scheme.is_none())
        .unwrap_or(false)
}

/// Resolves `relative` against `base` following RFC 3986 section 5.
///
/// A reference with a scheme is returned as-is; "/x" is resolved against the
/// base host, "x" against the base path, and "//host/x" keeps the base scheme.
/// An empty reference keeps the base path and query but drops its fragment.
fn url_join(base: &str, relative: &str) -> Option<String> {
    let base_text = base.trim();
    let relative = relative.trim();
    if relative.is_empty() {
        let mut base = parse_uri(base_text, true)?;
        base.fragment = None;
        return Some(serialize(&base));
    }
    let rel = parse_uri(relative, false)?;
    if rel.scheme.is_some() {
        return Some(relative.to_string());
    }
    let base = parse_uri(base_text, true)?;
    let target = if rel.authority.is_some() {
        Uri {
            scheme: base.scheme,
            authority: rel.authority,
            path: if rel
                .path
                .split('/')
                .any(|segment| segment == "." || segment == "..")
            {
                Cow::Owned(remove_dot_segments(&rel.path))
            } else {
                rel.path
            },
            query: rel.query,
            fragment: rel.fragment,
        }
    } else {
        let path;
        let query;
        if rel.path.is_empty() {
            path = base.path;
            query = rel.query.or(base.query);
        } else if rel.path.starts_with('/') {
            path = if rel
                .path
                .split('/')
                .any(|segment| segment == "." || segment == "..")
            {
                Cow::Owned(remove_dot_segments(&rel.path))
            } else {
                rel.path
            };
            query = rel.query;
        } else {
            let merged = merge_paths(&base, &rel.path);
            path = if merged
                .split('/')
                .any(|segment| segment == "." || segment == "..")
            {
                Cow::Owned(remove_dot_segments(&merged))
            } else {
                merged
            };
            query = rel.query;
        }
        Uri {
            scheme: base.scheme,
            authority: base.authority,
            path,
            query,
            fragment: rel.fragment,
        }
    };
    Some(serialize(&target))
}

/// Whether a host names the local machine: localhost, 127.0.0.1 or ::1.
/// Bracketed IPv6 literals and a trailing dot are tolerated.
fn host_is_localhost(host: &str) -> bool {
    let host = host.trim();
    let host = host.strip_suffix('.').unwrap_or(host);
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Minimal RFC 3986 URI reference parser (the url crate is not available here).
// ---------------------------------------------------------------------------

/// One URI reference kept as slices of the trimmed input.
struct Uri<'a> {
    scheme: Option<Cow<'a, str>>,
    authority: Option<Authority<'a>>,
    path: Cow<'a, str>,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

/// The authority component: userinfo, host and an optional port.
struct Authority<'a> {
    userinfo: Option<&'a str>,
    host: Cow<'a, str>,
    port: Option<u16>,
}

/// Parses a URI reference (RFC 3986 section 4.1).
///
/// When `allow_bare_authority` is set, input without a scheme may start with a
/// host-like segment ("example.com/path"), which is treated as an authority so
/// the standalone url_* helpers accept real-world URLs. url_join parses its
/// relative reference with this disabled, keeping "x" a path.
///
/// The returned reference borrows from `input`; nothing is copied unless a
/// component needs normalization (uppercase scheme or an escaped host).
fn parse_uri<'a>(input: &'a str, allow_bare_authority: bool) -> Option<Uri<'a>> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    // Whitespace and control characters are rejected. The byte scan covers
    // ASCII; the char scan only runs for non-ASCII text.
    if input.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    if !input.is_ascii() && input.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let mut rest = input;
    let mut scheme = None;
    if let Some((candidate, after)) = split_scheme(rest) {
        // "localhost:8080" is a host and a port, not a scheme named
        // "localhost", when bare authorities are allowed.
        let host_port = allow_bare_authority
            && candidate.eq_ignore_ascii_case("localhost")
            && after
                .as_bytes()
                .first()
                .map_or(false, |b| b.is_ascii_digit());
        if !host_port {
            scheme = Some(if candidate.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(candidate.to_ascii_lowercase())
            } else {
                Cow::Borrowed(candidate)
            });
            rest = after;
        }
    }
    let mut authority = None;
    if let Some(after) = rest.strip_prefix("//") {
        let end = after
            .bytes()
            .position(|b| b == b'/' || b == b'?' || b == b'#')
            .unwrap_or(after.len());
        let (text, tail) = after.split_at(end);
        if !text.is_empty() {
            authority = Some(parse_authority(text)?);
        }
        rest = tail;
    } else if scheme.is_none() && allow_bare_authority && !rest.starts_with('/') {
        let end = rest
            .bytes()
            .position(|b| b == b'/' || b == b'?' || b == b'#')
            .unwrap_or(rest.len());
        let (text, tail) = rest.split_at(end);
        if looks_like_host(text) {
            authority = Some(parse_authority(text)?);
            rest = tail;
        }
    }
    // Split path, query and fragment with a single delimiter scan.
    let tail_start = rest
        .bytes()
        .position(|b| b == b'?' || b == b'#')
        .unwrap_or(rest.len());
    let (path, tail) = rest.split_at(tail_start);
    let (query, fragment) = if let Some(after) = tail.strip_prefix('?') {
        match after.bytes().position(|b| b == b'#') {
            Some(i) => (Some(&after[..i]), Some(&after[i + 1..])),
            None => (Some(after), None),
        }
    } else if let Some(after) = tail.strip_prefix('#') {
        (None, Some(after))
    } else {
        (None, None)
    };
    Some(Uri {
        scheme,
        authority,
        path: Cow::Borrowed(path),
        query,
        fragment,
    })
}

/// Splits a leading "scheme:" when the prefix is a valid scheme name.
///
/// A prefix containing a dot ("example.com:8080") is treated as a host, not
/// as a scheme, unless it is followed by "//".
fn split_scheme(input: &str) -> Option<(&str, &str)> {
    let colon = input.find(':')?;
    let candidate = &input[..colon];
    let mut bytes = candidate.bytes();
    let first_ok = bytes
        .next()
        .map(|b| b.is_ascii_alphabetic())
        .unwrap_or(false);
    let rest_ok = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.');
    let after = &input[colon + 1..];
    if !first_ok || !rest_ok || (candidate.as_bytes().contains(&b'.') && !after.starts_with("//")) {
        return None;
    }
    Some((candidate, after))
}

/// Heuristic for scheme-less input: does this segment look like a host?
fn looks_like_host(segment: &str) -> bool {
    let host_port = match segment.rfind('@') {
        Some(i) => &segment[i + 1..],
        None => segment,
    };
    if host_port.is_empty() {
        return false;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => &rest[..end],
            None => return false,
        }
    } else if host_port.bytes().filter(|&b| b == b':').count() > 1 {
        host_port
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => host_port,
        }
    };
    !host.is_empty()
        && !host.starts_with('.')
        && host.bytes().any(|b| b.is_ascii_alphanumeric())
        && (host.contains('.')
            || host.eq_ignore_ascii_case("localhost")
            || host.parse::<IpAddr>().is_ok())
}

/// Parses "[userinfo@]host[:port]" with bracketed IPv6 support.
fn parse_authority<'a>(text: &'a str) -> Option<Authority<'a>> {
    let (userinfo, host_port) = match text.rfind('@') {
        Some(i) => (Some(&text[..i]), &text[i + 1..]),
        None => (None, text),
    };
    if host_port.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(port_text) = after.strip_prefix(':') {
            if port_text.is_empty() {
                None
            } else {
                Some(parse_port(port_text)?)
            }
        } else {
            return None;
        };
        (host, port)
    } else if host_port.bytes().filter(|&b| b == b':').count() > 1 {
        // Lenient: an unbracketed IPv6 literal, never followed by a port.
        (host_port, None)
    } else {
        match host_port.rsplit_once(':') {
            Some((host, "")) => (host, None),
            Some((host, port_text)) => (host, Some(parse_port(port_text)?)),
            None => (host_port, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(Authority {
        userinfo,
        host: normalize_host(host),
        port,
    })
}

/// Parses a decimal port number (0..=65535).
fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Well-known default port for the schemes the helpers know about.
fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// RFC 3986 section 5.3 merge: keep the base path up to its last "/".
fn merge_paths<'a>(base: &Uri<'_>, relative: &'a str) -> Cow<'a, str> {
    if base.authority.is_some() && base.path.is_empty() {
        let mut out = String::with_capacity(1 + relative.len());
        out.push('/');
        out.push_str(relative);
        return Cow::Owned(out);
    }
    match base.path.rfind('/') {
        Some(i) => {
            let mut out = String::with_capacity(i + 1 + relative.len());
            out.push_str(&base.path.as_ref()[..=i]);
            out.push_str(relative);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(relative),
    }
}

/// RFC 3986 section 5.2.4 dot-segment removal. The remaining input is kept as
/// a slice, so no quadratic reallocation happens.
fn remove_dot_segments(path: &str) -> String {
    let mut output = String::with_capacity(path.len());
    let mut input = path;
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            pop_last_segment(&mut output);
        } else if input == "/.." {
            input = "/";
            pop_last_segment(&mut output);
        } else if input == "." || input == ".." {
            input = "";
        } else {
            let start = if input.starts_with('/') { 1 } else { 0 };
            let end = input[start..]
                .find('/')
                .map(|i| i + start)
                .unwrap_or(input.len());
            output.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    output
}

/// Drops the last segment of an output path (RFC 3986 5.2.4 step 2C).
fn pop_last_segment(output: &mut String) {
    match output.rfind('/') {
        Some(i) => output.truncate(i),
        None => output.clear(),
    }
}

/// Rebuilds a URI reference from its components.
fn serialize(uri: &Uri<'_>) -> String {
    let mut capacity = uri.path.len();
    if let Some(scheme) = &uri.scheme {
        capacity += scheme.len() + 1;
    }
    if let Some(authority) = &uri.authority {
        capacity += 2;
        if let Some(userinfo) = authority.userinfo {
            capacity += userinfo.len() + 1;
        }
        capacity += authority.host.len();
        if authority.host.contains(':') {
            capacity += 2;
        }
        if authority.port.is_some() {
            capacity += 6;
        }
    }
    if let Some(query) = &uri.query {
        capacity += query.len() + 1;
    }
    if let Some(fragment) = &uri.fragment {
        capacity += fragment.len() + 1;
    }
    let mut out = String::with_capacity(capacity);
    if let Some(scheme) = &uri.scheme {
        out.push_str(scheme);
        out.push(':');
    }
    if let Some(authority) = &uri.authority {
        out.push_str("//");
        if let Some(userinfo) = authority.userinfo {
            out.push_str(userinfo);
            out.push('@');
        }
        out.push_str(&format_host(&authority.host));
        if let Some(port) = authority.port {
            out.push(':');
            let _ = write!(out, "{port}");
        }
    }
    out.push_str(&uri.path);
    if let Some(query) = &uri.query {
        out.push('?');
        out.push_str(query);
    }
    if let Some(fragment) = &uri.fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// Serializes a host, bracketing IPv6 literals again.
fn format_host(host: &str) -> String {
    let mut out = String::with_capacity(host.len() + 2);
    push_host(&mut out, host);
    out
}

/// Appends a host to `out`, bracketing IPv6 literals again.
fn push_host(out: &mut String, host: &str) {
    if host.contains(':') {
        out.push('[');
        out.push_str(host);
        out.push(']');
    } else {
        out.push_str(host);
    }
}

/// Normalizes a host per RFC 3986 section 6.2.2: percent-encoded unreserved
/// characters are decoded, other escapes get uppercase hex digits, and
/// letters are lowercased.
///
/// A host that already is lowercase and escape-free is returned as a slice of
/// the input (`Cow::Borrowed`).
fn normalize_host(host: &str) -> Cow<'_, str> {
    if !host.bytes().any(|b| b == b'%' || b.is_ascii_uppercase()) {
        return Cow::Borrowed(host);
    }
    let bytes = host.as_bytes();
    let mut out = String::with_capacity(host.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                let decoded = (hi << 4) | lo;
                if decoded.is_ascii() {
                    let c = (decoded as char).to_ascii_lowercase();
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
                        out.push(c);
                        i += 3;
                        continue;
                    }
                }
                out.push('%');
                out.push(hex_char(hi));
                out.push(hex_char(lo));
                i += 3;
                continue;
            }
        }
        match host[i..].chars().next() {
            Some(c) => {
                out.push(c.to_ascii_lowercase());
                i += c.len_utf8();
            }
            None => break,
        }
    }
    Cow::Owned(out)
}

/// Value of one hex digit, or None when the byte is not a hex digit.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Uppercase hex digit for a value in 0..=15.
fn hex_char(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10 => 'A',
        11 => 'B',
        12 => 'C',
        13 => 'D',
        14 => 'E',
        _ => 'F',
    }
}

/// Percent-decodes query text ("+" becomes a space). Invalid escapes are
/// kept literally and invalid UTF-8 is replaced with U+FFFD.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    if !bytes.iter().any(|&b| b == b'%' || b == b'+') {
        return text.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi << 4) | lo);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    match String::from_utf8(out) {
        Ok(decoded) => decoded,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::register;
    use rusqlite::Connection;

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

    #[test]
    fn mac_addresses_are_normalized() -> rusqlite::Result<()> {
        let db = setup()?;
        let expected = Some("AA:BB:CC:DD:EE:FF".to_string());
        assert_eq!(
            query_text(&db, "select mac_normalize('aa:bb:cc:dd:ee:ff')")?,
            expected
        );
        assert_eq!(
            query_text(&db, "select mac_normalize('AA-BB-CC-DD-EE-FF')")?,
            expected
        );
        assert_eq!(
            query_text(&db, "select mac_normalize('aabb.ccdd.eeff')")?,
            expected
        );
        assert_eq!(
            query_text(&db, "select mac_normalize('aabbccddeeff')")?,
            expected
        );
        assert_eq!(
            query_text(&db, "select mac_normalize('aa bb cc dd ee ff')")?,
            expected
        );
        assert_eq!(query_text(&db, "select mac_normalize('aa:bb:cc')")?, None);
        assert_eq!(
            query_text(&db, "select mac_normalize('zz:bb:cc:dd:ee:ff')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn url_components_are_extracted() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                "select url_host('https://user:pass@Example.com:8443/a/b?x=1&y=2#frag')"
            )?,
            Some("example.com".to_string())
        );
        assert_eq!(
            query_int(&db, "select url_port('https://example.com/a')")?,
            Some(443)
        );
        assert_eq!(
            query_int(&db, "select url_port('http://example.com/a')")?,
            Some(80)
        );
        assert_eq!(
            query_int(&db, "select url_port('https://example.com:8443/a')")?,
            Some(8443)
        );
        assert_eq!(
            query_int(&db, "select url_port('ftp://example.com/a')")?,
            None
        );
        assert_eq!(
            query_text(&db, "select url_path('https://example.com/a/b?x=1')")?,
            Some("/a/b".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_path('https://example.com')")?,
            Some("/".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_query('https://example.com/a?x=1&y=2')")?,
            Some("x=1&y=2".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_query('https://example.com/a')")?,
            Some(String::new())
        );
        assert_eq!(
            query_text(&db, "select url_origin('https://example.com/a/b')")?,
            Some("https://example.com".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_origin('https://example.com:8443/a')")?,
            Some("https://example.com:8443".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_origin('https://example.com:443/a')")?,
            Some("https://example.com".to_string())
        );
        Ok(())
    }

    #[test]
    fn schemes_are_extracted() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(&db, "select url_scheme('HTTPS://Example.com/x')")?,
            Some("https".to_string())
        );
        assert_eq!(query_text(&db, "select url_scheme('/a/b')")?, None);
        assert_eq!(
            query_text(&db, "select url_scheme('localhost:8080')")?,
            None
        );
        assert_eq!(
            query_text(&db, "select url_scheme('mailto:a@b')")?,
            Some("mailto".to_string())
        );
        Ok(())
    }

    #[test]
    fn url_references_are_classified_and_resolved() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_int(&db, "select url_is_absolute('https://example.com/a')")?,
            Some(1)
        );
        assert_eq!(query_int(&db, "select url_is_absolute('/a/b')")?, Some(0));
        assert_eq!(query_int(&db, "select url_is_absolute('a/b')")?, Some(0));
        assert_eq!(
            query_text(&db, "select url_join('https://example.com/a/b', '/x')")?,
            Some("https://example.com/x".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_join('https://example.com/a/b', 'x')")?,
            Some("https://example.com/a/x".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_join('https://example.com/a/b', '../c')")?,
            Some("https://example.com/c".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                "select url_join('https://example.com/a/b', 'http://other.com/y')"
            )?,
            Some("http://other.com/y".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                "select url_join('https://example.com/a/b', '//cdn.example.com/z')"
            )?,
            Some("https://cdn.example.com/z".to_string())
        );
        Ok(())
    }

    #[test]
    fn localhost_hosts_are_detected() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_int(&db, "select host_is_localhost('localhost')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select host_is_localhost('LOCALHOST')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select host_is_localhost('127.0.0.1')")?,
            Some(1)
        );
        assert_eq!(query_int(&db, "select host_is_localhost('::1')")?, Some(1));
        assert_eq!(
            query_int(&db, "select host_is_localhost('[::1]')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select host_is_localhost('[::1].')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select host_is_localhost('example.com')")?,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn invalid_input_yields_null() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(query_text(&db, "select url_host('not a url')")?, None);
        assert_eq!(query_text(&db, "select url_host('')")?, None);
        assert_eq!(
            query_text(&db, "select url_path('https://example.com:notaport/')")?,
            None
        );
        assert_eq!(query_text(&db, "select url_origin('/relative')")?, None);
        Ok(())
    }

    #[test]
    fn hosts_ports_and_origins_are_rfc_aware() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(&db, "select url_host('http://[::1]:8080/x')")?,
            Some("::1".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_origin('http://[::1]:8080/x')")?,
            Some("http://[::1]:8080".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                "select url_origin('http://user:pass@Example.com:80/x')"
            )?,
            Some("http://example.com".to_string())
        );
        assert_eq!(
            query_int(&db, "select url_port('https://example.com:/x')")?,
            Some(443)
        );
        assert_eq!(
            query_int(&db, "select url_port('localhost:8080')")?,
            Some(8080)
        );
        assert_eq!(
            query_text(&db, "select url_host('localhost:8080/x')")?,
            Some("localhost".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_host('http://ex%41mple.com/')")?,
            Some("example.com".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_host('https://example.com:99999/x')")?,
            None
        );
        assert_eq!(query_text(&db, "select url_host('http://[::1/x')")?, None);
        Ok(())
    }

    #[test]
    fn fragments_can_be_read_and_stripped() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                "select url_fragment('https://example.com/a?x=1#section')"
            )?,
            Some("section".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_fragment('https://example.com/a')")?,
            Some(String::new())
        );
        assert_eq!(
            query_text(
                &db,
                "select url_strip_fragment('https://example.com/a?x=1#section')"
            )?,
            Some("https://example.com/a?x=1".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_strip_fragment('https://example.com/a#')")?,
            Some("https://example.com/a".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_strip_fragment('not a url')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn query_parameters_are_decoded() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                "select query_get('https://example.com/?a=1&b=hello%20world', 'b')"
            )?,
            Some("hello world".to_string())
        );
        assert_eq!(
            query_text(&db, "select query_get('https://example.com/?q=a+b', 'q')")?,
            Some("a b".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                "select query_get('https://example.com/?a%20b=1', 'a b')"
            )?,
            Some("1".to_string())
        );
        assert_eq!(
            query_text(&db, "select query_get('https://example.com/?flag', 'flag')")?,
            Some(String::new())
        );
        assert_eq!(
            query_text(&db, "select query_get('https://example.com/?a=1', 'z')")?,
            None
        );
        assert_eq!(
            query_text(&db, "select query_get('https://example.com/', 'a')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn urls_are_normalized() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(
                &db,
                "select url_normalize('HTTP://Example.COM:80/a/./b/../c')"
            )?,
            Some("http://example.com/a/c".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_normalize('https://example.com')")?,
            Some("https://example.com/".to_string())
        );
        assert_eq!(
            query_text(&db, "select url_normalize('https://example.com:8443/')")?,
            Some("https://example.com:8443/".to_string())
        );
        assert_eq!(
            query_text(
                &db,
                "select url_normalize('https://example.com/a/../b?q=1#f')"
            )?,
            Some("https://example.com/b?q=1#f".to_string())
        );
        Ok(())
    }

    #[test]
    fn relative_urls_are_classified() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(query_int(&db, "select url_is_relative('/a/b')")?, Some(1));
        assert_eq!(
            query_int(&db, "select url_is_relative('//cdn.example.com/x')")?,
            Some(1)
        );
        assert_eq!(
            query_int(&db, "select url_is_relative('https://example.com')")?,
            Some(0)
        );
        assert_eq!(
            query_int(&db, "select url_is_relative('mailto:a@b')")?,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn url_join_follows_rfc3986_examples() -> rusqlite::Result<()> {
        let db = setup()?;
        let base = "http://a/b/c/d;p?q";
        let cases = [
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q#s"),
            ("g#s", "http://a/b/c/g#s"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g#s/../x", "http://a/b/c/g#s/../x"),
            ("http:g", "http:g"),
        ];
        for (relative, expected) in cases {
            let sql = format!("select url_join('{}', '{}')", base, relative);
            assert_eq!(
                query_text(&db, &sql)?,
                Some(expected.to_string()),
                "base={base} relative={relative}"
            );
        }
        assert_eq!(
            query_text(&db, "select url_join('https://example.com/a#old', '')")?,
            Some("https://example.com/a".to_string())
        );
        Ok(())
    }
}
