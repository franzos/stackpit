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
    let Some(rest) = trimmed.strip_prefix("http://") else {
        if trimmed.starts_with("https://") {
            return Ok(());
        }
        anyhow::bail!("auth.oauth.issuer_url must start with http:// or https://, got '{trimmed}'");
    };
    if is_loopback_host(rest) {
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
    url.trim()
        .strip_prefix("http://")
        .is_some_and(|rest| !is_loopback_host(rest))
}

/// `rest` is the URL after `scheme://`.
fn is_loopback_host(rest: &str) -> bool {
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_only = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    // `host.containers.internal` is a loopback alias on Podman/Docker Desktop.
    matches!(
        host_only,
        "localhost" | "127.0.0.1" | "[::1]" | "::1" | "host.containers.internal"
    )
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
}
