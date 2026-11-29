//! Reading a postgres URL: the server it names, its cluster, and text with
//! its password masked.

/// The server a postgres URL names, without its login: `host:port/database`
/// (the host a decoded socket directory when it is one; port 5432 when
/// absent).
pub(crate) fn server_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let parameter = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
            .map(percent_decoded)
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && (!host.starts_with('[') || host.ends_with(']')) =>
        {
            (percent_decoded(host), port.to_string())
        }
        _ => (percent_decoded(authority), String::new()),
    };
    let host = if host.is_empty() {
        parameter("host").unwrap_or_default()
    } else {
        host
    };
    let port = if port.is_empty() {
        parameter("port").unwrap_or_else(|| "5432".to_string())
    } else {
        port
    };
    let database = if path.is_empty() {
        parameter("dbname").unwrap_or_default()
    } else {
        percent_decoded(path)
    };
    format!("{host}:{port}/{database}")
}

/// `text` with the password of `url` (as written, and decoded) masked: what
/// a probe says about the URL reaches the record without it.
pub(crate) fn without_password(text: &str, url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = rest.split('/').next().unwrap_or(rest);
    let mut secrets: Vec<String> = Vec::new();
    if let Some((login, _)) = authority.rsplit_once('@')
        && let Some((_, password)) = login.split_once(':')
    {
        secrets.push(password.to_string());
    }
    for pair in query.split('&') {
        if let Some(password) = pair.strip_prefix("password=") {
            secrets.push(password.to_string());
        }
    }
    let decoded: Vec<String> = secrets
        .iter()
        .map(|secret| percent_decoded(secret))
        .collect();
    secrets.extend(decoded);
    // The longest first, so a password that contains another is masked whole.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut text = text.to_string();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret.as_str(), "***");
    }
    text
}

/// `%XX` escapes decoded; anything else as it is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                // Two hex digits make one byte.
                out.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
                index += 3;
            }
            (byte, _, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The cluster a postgres URL names: its host, with a percent-encoded
/// socket directory decoded and `localhost`/`::1` read as 127.0.0.1, and
/// its port (5432 when absent).
pub(super) fn cluster_of(url: &str) -> (String, String) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && (!host.starts_with('[') || host.ends_with(']')) =>
        {
            (host, port)
        }
        _ => (authority, "5432"),
    };
    let host = host.replace("%2F", "/").replace("%2f", "/");
    let host = match host.trim_start_matches('[').trim_end_matches(']') {
        "localhost" | "::1" | "127.0.0.1" => "127.0.0.1".to_string(),
        _ => host.trim_end_matches('/').to_string(),
    };
    (host, port.to_string())
}
