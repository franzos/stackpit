use anyhow::Result;

/// Extract `scheme://host[:port]` from an absolute http(s) URL.
pub(crate) fn url_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", trimmed.strip_prefix("http://")?)
    };
    let host = rest.split(['/', '?', '#']).next()?;
    if host.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

/// Reject non-absolute-http(s) URLs in operator config so `javascript:` /
/// `//host` / bare-path values can't reach the RP-initiated logout bounce.
pub(super) fn validate_absolute_http_url(field: &str, value: Option<&str>) -> Result<()> {
    let Some(url) = value else {
        return Ok(());
    };
    let trimmed = url.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{field} is set to an empty string -- remove the key or set a real URL");
    }
    let host_start = if let Some(rest) = trimmed.strip_prefix("https://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else {
        anyhow::bail!("{field} must start with http:// or https://, got '{trimmed}'");
    };
    let host = host_start.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        anyhow::bail!("{field} '{trimmed}' is missing a host component");
    }
    Ok(())
}

/// Force HTTPS for `issuer_url` (except loopback). A plain-HTTP Hydra
/// behind a TLS terminator leaks http:// endpoints into RP-initiated logout
/// and bearer validation.
pub(super) fn validate_issuer_url_scheme(issuer: &str) -> Result<()> {
    let trimmed = issuer.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "auth.oauth.issuer_url is set to an empty string -- remove the key or set a real URL"
        );
    }
    if trimmed.starts_with("https://") {
        return Ok(());
    }
    if !trimmed.starts_with("http://") {
        anyhow::bail!("auth.oauth.issuer_url must start with http:// or https://, got '{trimmed}'");
    }
    if is_loopback_url(trimmed) {
        return Ok(());
    }
    anyhow::bail!(
        "auth.oauth.issuer_url '{trimmed}' uses http:// with a non-loopback host -- HTTPS is \
         required. If Hydra is behind a TLS terminator, point issuer_url at the public HTTPS \
         URL instead of the internal http:// listener."
    )
}

/// `true` for an `http://` URL whose host is not loopback.
pub(super) fn is_plain_http_remote(url: &str) -> bool {
    let url = url.trim();
    url.starts_with("http://") && !is_loopback_url(url)
}

pub(crate) fn is_loopback_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    match url.host() {
        // `host.containers.internal` is a loopback alias on Podman/Docker Desktop.
        Some(url::Host::Domain(host)) => matches!(host, "localhost" | "host.containers.internal"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_remote_is_flagged() {
        assert!(is_plain_http_remote("http://hydra:4445"));
        for url in [
            "http://127.0.0.1:4445",
            "http://[::1]:1",
            "http://localhost",
            "https://x",
        ] {
            assert!(!is_plain_http_remote(url), "{url}");
        }
    }

    #[test]
    fn ipv6_loopback_without_a_port_is_loopback() {
        for url in [
            "http://[::1]",
            "http://[::1]/",
            "http://[::1]:4444",
            "http://127.0.0.1",
            "http://127.0.0.1:4444",
            "http://127.0.0.2",
            "http://localhost",
            "http://localhost:4444/path",
            "http://LOCALHOST",
            "http://host.containers.internal:4444",
        ] {
            assert!(is_loopback_url(url), "{url}");
            assert!(validate_issuer_url_scheme(url).is_ok(), "{url}");
            assert!(!is_plain_http_remote(url), "{url}");
        }
        for url in [
            "http://localhost.evil.test",
            "http://127.0.0.1.evil.test",
            "http://localhost@evil.test",
            "http://localhost:x@evil.test",
            "http://[::1]:x@evil.test",
            "http://0.0.0.0",
            "http://[::]",
            "http://[::1",
        ] {
            assert!(!is_loopback_url(url), "{url}");
            assert!(validate_issuer_url_scheme(url).is_err(), "{url}");
            assert!(is_plain_http_remote(url), "{url}");
        }
    }
}
