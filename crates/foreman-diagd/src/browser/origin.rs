use super::{BrowserError, BrowserError as BE};

fn parse_host_and_port(auth: &str) -> Result<(String, Option<u16>), BrowserError> {
    if auth.is_empty()
        || auth.contains(['/', '?', '#', '@', '\\'])
        || auth.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(BE::InvalidParam(format!("bad authority {auth:?}")));
    }
    let (host, port_s) = if let Some(rest) = auth.strip_prefix('[') {
        let (ip, tail) = rest
            .split_once(']')
            .ok_or_else(|| BE::InvalidParam(format!("unclosed bracket in {auth:?}")))?;
        let port = match tail {
            "" => None,
            t => Some(
                t.strip_prefix(':')
                    .ok_or_else(|| BE::InvalidParam(format!("bad ipv6 port in {auth:?}")))?,
            ),
        };
        (format!("[{}]", ip.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = auth.rsplit_once(':') {
        (h.to_ascii_lowercase(), Some(p))
    } else {
        (auth.to_ascii_lowercase(), None)
    };
    let host_ok = if host.starts_with('[') {
        host.len() >= 3
            && host[1..host.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':')
    } else {
        !host.is_empty()
            && !host.starts_with('.')
            && !host.ends_with('.')
            && !host.contains("..")
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    };
    if !host_ok {
        return Err(BE::InvalidParam(format!("invalid host {host:?}")));
    }
    let port = match port_s {
        None => None,
        Some(ps) => {
            let p: u16 = ps
                .parse()
                .ok()
                .filter(|&p| p >= 1)
                .ok_or_else(|| BE::InvalidParam(format!("invalid port {ps:?}")))?;
            Some(p)
        }
    };
    Ok((host, port))
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "localhost" || host == "[::1]"
}

/// Validates and normalizes `app_origin`, restricting to loopback unless listed in `allowed`.
pub fn validate_app_origin_with_allowlist(
    raw: &str,
    allowed: &[String],
) -> Result<String, BrowserError> {
    if raw.is_empty() || raw != raw.trim() {
        return Err(BE::InvalidParam(format!("bad origin {raw:?}")));
    }
    let (scheme, rest) = raw
        .strip_prefix("http://")
        .map(|r| ("http", r))
        .or_else(|| raw.strip_prefix("https://").map(|r| ("https", r)))
        .ok_or_else(|| BE::InvalidParam(format!("bad origin {raw:?}")))?;
    let auth = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = parse_host_and_port(auth)?;
    let normalized = match port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    };
    if !is_loopback_host(&host) && !allowed.iter().any(|a| a.eq_ignore_ascii_case(&normalized)) {
        return Err(BE::CrossOriginRefused(format!(
            "non-loopback app_origin {normalized:?} not allowlisted"
        )));
    }
    Ok(normalized)
}

/// Convenience wrapper restricting `app_origin` strictly to loopback (`127.0.0.1`, `localhost`, `[::1]`).
pub fn validate_app_origin(raw: &str) -> Result<String, BrowserError> {
    validate_app_origin_with_allowlist(raw, &[])
}

pub fn validate_same_origin_target_with_allowlist(
    app_origin: &str,
    target: &str,
    allowed: &[String],
) -> Result<String, BrowserError> {
    let origin = validate_app_origin_with_allowlist(app_origin, allowed)?;
    if target.is_empty()
        || target != target.trim()
        || target.contains('\\')
        || target.chars().any(|c| c.is_control() || c == '\0')
    {
        return Err(BE::InvalidParam("invalid navigate url".into()));
    }
    if target.starts_with("//") {
        return Err(BE::CrossOriginRefused("protocol-relative URL".into()));
    }
    if target.starts_with('/') {
        return Ok(format!("{origin}{target}"));
    }
    if let Some((scheme, rest)) = target.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(BE::CrossOriginRefused(format!(
                "non-HTTP scheme {target:?}"
            )));
        }
        let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
        let (host, port) = parse_host_and_port(auth)?;
        let got = match port {
            Some(p) => format!("{scheme}://{host}:{p}"),
            None => format!("{scheme}://{host}"),
        };
        if got != origin {
            return Err(BE::CrossOriginRefused(format!("{got} != {origin}")));
        }
        return Ok(target.to_owned());
    }
    if target.contains(':') {
        return Err(BE::CrossOriginRefused(format!(
            "non-HTTP scheme {target:?}"
        )));
    }
    Ok(format!("{origin}/{target}"))
}

pub fn validate_same_origin_target(app_origin: &str, target: &str) -> Result<String, BrowserError> {
    validate_same_origin_target_with_allowlist(app_origin, target, &[])
}
