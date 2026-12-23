use anyhow::Result;
use oidc_relying_party::discovery::ClientAuthMethod;
use secrecy::ExposeSecret;
use std::path::Path;

use super::url::{
    is_plain_http_remote, url_origin, validate_absolute_http_url, validate_issuer_url_scheme,
};
use super::{Category, Config, StorageConfig};

/// Hard cap on `refresh_token_max_ttl_secs`. Larger values would let
/// revocation markers accumulate for months.
const REFRESH_TOKEN_MAX_TTL_CAP_SECS: u64 = 90 * 24 * 3600;

/// Cap for `auth.mcp.cache_max_ttl_secs`. Higher values let scope/audience
/// rotations linger past the next IdP rotation.
const BEARER_CACHE_MAX_TTL_CAP_SECS: u64 = 300;

/// Minimum length of `STACKPIT_METRICS_TOKEN`.
pub const MIN_SECRET_LEN: usize = 16;

/// Minimum length of `admin_token`: it is also the login secret and the CSRF HMAC key.
pub const MIN_ADMIN_TOKEN_LEN: usize = 32;

impl Config {
    /// Catches misconfigurations early; call right after loading.
    pub fn validate(&self) -> Result<()> {
        use std::net::SocketAddr;

        self.server
            .bind
            .parse::<SocketAddr>()
            .map_err(|e| anyhow::anyhow!("invalid server.bind '{}': {e}", self.server.bind))?;

        self.server.ingest_bind.parse::<SocketAddr>().map_err(|e| {
            anyhow::anyhow!(
                "invalid server.ingest_bind '{}': {e}",
                self.server.ingest_bind
            )
        })?;

        crate::util::network::TrustedProxies::parse(&self.server.trusted_proxies)
            .map_err(anyhow::Error::msg)?;

        validate_absolute_http_url("server.external_url", self.server.external_url.as_deref())?;
        validate_absolute_http_url(
            "server.external_ingest_url",
            self.server.external_ingest_url.as_deref(),
        )?;

        // OIDC redirect URIs: misconfig would become an open redirect at
        // logout. Reject anything that isn't an absolute http(s) URL.
        validate_absolute_http_url(
            "auth.oauth.redirect_uri",
            self.auth.oauth.redirect_uri.as_deref(),
        )?;
        validate_absolute_http_url(
            "auth.oauth.post_logout_redirect_uri",
            self.auth.oauth.post_logout_redirect_uri.as_deref(),
        )?;

        // Cross-origin post-logout target: a typo'd host bounces the user
        // somewhere unexpected via Hydra's redirect. Require explicit opt-in.
        if let (Some(post), Some(ext)) = (
            self.auth.oauth.post_logout_redirect_uri.as_deref(),
            self.server.external_url.as_deref(),
        ) {
            if let (Some(post_host), Some(ext_host)) = (url_origin(post), url_origin(ext)) {
                if post_host != ext_host {
                    if !self.auth.oauth.post_logout_allow_cross_origin {
                        anyhow::bail!(
                            "auth.oauth.post_logout_redirect_uri origin '{post_host}' differs \
                             from server.external_url origin '{ext_host}'. Set \
                             auth.oauth.post_logout_allow_cross_origin = true to opt in."
                        );
                    }
                    tracing::warn!(
                        "auth.oauth.post_logout_redirect_uri origin '{post_host}' differs from \
                         server.external_url origin '{ext_host}' (allowed via \
                         post_logout_allow_cross_origin)"
                    );
                }
            }
        }

        let db_path = Path::new(&self.storage.path);
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    anyhow::anyhow!(
                        "cannot create database directory '{}': {e}",
                        parent.display()
                    )
                })?;
            }
        }

        if let Some(ref token) = self.server.admin_token {
            let trimmed = token.expose_secret().trim();
            if trimmed.is_empty() {
                anyhow::bail!(
                    "server.admin_token is set but empty — either remove it or set a real token"
                );
            }
            if trimmed.len() < MIN_ADMIN_TOKEN_LEN {
                anyhow::bail!(
                    "server.admin_token is too short ({} chars) — use at least \
                     {MIN_ADMIN_TOKEN_LEN} characters; generate one with `openssl rand -hex 32`",
                    trimmed.len()
                );
            }
        }

        // Non-loopback bind + auth without Secure cookies = session cookies
        // sniffable over plain HTTP.
        let admin_loopback = self
            .server
            .bind
            .parse::<SocketAddr>()
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false);
        if self.auth_enabled() && !admin_loopback && !self.server.force_secure_cookies {
            anyhow::bail!(
                "server.bind '{}' is not loopback and auth is enabled, but \
                 server.force_secure_cookies = false. Hostile-internet deployments \
                 MUST set force_secure_cookies = true so session cookies are flagged \
                 Secure and not sniffable over plain HTTP. Bind to 127.0.0.1 only if \
                 you really intend plain HTTP.",
                self.server.bind
            );
        }

        // Unprotected admin UI: only allowed on loopback with explicit
        // `no_auth_loopback_acknowledged = true`. OAuth-only is also fine.
        if self.server.admin_token.is_none() && !self.auth.oauth.is_enabled() {
            let loopback = self
                .server
                .bind
                .parse::<SocketAddr>()
                .map(|addr| addr.ip().is_loopback())
                .unwrap_or(false);
            if !loopback || !self.server.no_auth_loopback_acknowledged {
                anyhow::bail!(
                    "no auth mode configured; refusing to start. Set either `server.admin_token`, \
                     enable `[auth.oauth]`, or bind to loopback and acknowledge with \
                     `server.no_auth_loopback_acknowledged = true`."
                );
            }
            tracing::warn!(
                "no auth mode active; loopback-only deployment acknowledged via \
                 server.no_auth_loopback_acknowledged"
            );
        }

        self.validate_ingest_exposure()?;

        if let Some(email) = &self.email {
            use polymail::provider::smtp::SmtpTls;
            use polymail::ProviderConfig;

            // A locked mailer with no sender can never send; a locked API
            // provider likewise needs a non-empty token up front (SMTP's
            // credential is the connection block, validated below).
            if email.lock {
                if email.from_address.is_none() {
                    anyhow::bail!(
                        "email.lock = true but email.from_address is unset. A locked mailer \
                         needs a sender; set email.from_address or unset email.lock."
                    );
                }
                if let Some(token) = crate::providers::email::api_credential(&email.provider) {
                    if token.trim().is_empty() {
                        anyhow::bail!(
                            "email.lock = true but the provider token/api_key is empty. A locked \
                             API-provider mailer needs a credential; set it under [email] or \
                             unset email.lock."
                        );
                    }
                }
            }

            // polymail refuses SMTP-AUTH credentials over a plaintext connection
            // (ProviderConfig::build). We can't call build() here -- main() is
            // sync and runs before any Tokio runtime, and building the SMTP
            // transport needs one -- so surface that one misconfiguration
            // explicitly at startup instead.
            if let ProviderConfig::Smtp { tls, user, .. } = &email.provider {
                if user.is_some() && *tls == SmtpTls::None {
                    anyhow::bail!(
                        "email.tls = \"none\" but email.user is set; refusing to send \
                         credentials over a plaintext SMTP connection. Use tls = \"start_tls\" \
                         or \"implicit\", or drop the user for an anonymous relay."
                    );
                }
            }
        }

        for warning in retention_warnings(&self.storage) {
            tracing::warn!("{warning}");
        }

        // Rejected, not clamped: unlike the rate limits above, 0 empties the queue.
        if self.notifications.queue_retention_days <= 0 {
            anyhow::bail!(
                "notifications.queue_retention_days is {} -- it must be at least 1. \
                 0 purges every failed delivery on the next sweep rather than keeping \
                 them forever; unlike the rate limits above it, this field has no \
                 'unlimited' setting.",
                self.notifications.queue_retention_days
            );
        }
        if self.notifications.queue_max_per_integration <= 0 {
            anyhow::bail!(
                "notifications.queue_max_per_integration is {} -- it must be at least 1. \
                 0 empties the whole delivery queue on the next sweep rather than lifting \
                 the cap; unlike the rate limits above it, this field has no 'unlimited' \
                 setting.",
                self.notifications.queue_max_per_integration
            );
        }

        self.validate_auth()?;

        Ok(())
    }

    pub(crate) fn auth_enabled(&self) -> bool {
        self.server.admin_token.is_some() || self.auth.oauth.is_enabled()
    }

    /// Separate from `validate`, which every command runs: these only matter to `serve`.
    pub fn warn_insecure_setup(&self) {
        if self.session_cookies_unsecured() {
            tracing::warn!(
                "auth is enabled but session cookies are not Secure; set server.external_url to \
                 an https:// URL or server.force_secure_cookies = true"
            );
        }
        for (field, url) in self.plain_http_mcp_urls() {
            tracing::warn!("{field} '{url}' uses plain http to a non-loopback host");
        }
    }

    fn plain_http_mcp_urls(&self) -> Vec<(&'static str, &str)> {
        let mcp = &self.auth.mcp;
        if !mcp.is_enabled() {
            return Vec::new();
        }
        [
            ("auth.mcp.introspection_url", &mcp.introspection_url),
            ("auth.mcp.jwks_url", &mcp.jwks_url),
        ]
        .into_iter()
        .filter_map(|(field, url)| {
            let url = url.as_deref()?;
            is_plain_http_remote(url).then_some((field, url))
        })
        .collect()
    }

    fn session_cookies_unsecured(&self) -> bool {
        self.auth_enabled() && !self.server.cookies_should_be_secure()
    }

    /// OAuth/MCP validation: hard errors (insecure issuer URL, silently-empty
    /// audience) plus warnings for half-configured sections.
    fn validate_auth(&self) -> Result<()> {
        let oauth = &self.auth.oauth;

        if oauth.is_partially_configured() && !oauth.is_enabled() {
            tracing::warn!(
                "auth.oauth is partially configured -- issuer_url, client_id, client_secret \
                 and redirect_uri must all be set for OAuth to be enabled. Falling back to \
                 admin_token-only mode."
            );
        }

        if let Some(ref issuer) = oauth.issuer_url {
            validate_issuer_url_scheme(issuer)?;
        }

        if let Some(ref m) = oauth.token_endpoint_auth_method {
            if ClientAuthMethod::parse(m).is_err() {
                anyhow::bail!(
                    "auth.oauth.token_endpoint_auth_method '{}' is not supported; \
                     use client_secret_basic or client_secret_post",
                    m.trim().to_ascii_lowercase()
                );
            }
        }

        oauth.signing_algorithms()?;

        if oauth.is_enabled() && oauth.refresh_token_max_ttl_secs == 0 {
            anyhow::bail!(
                "auth.oauth.refresh_token_max_ttl_secs is 0, which would purge every stored \
                 refresh grant on the next hourly sweep. Pick a value between 1 second and \
                 90 days ({} seconds).",
                REFRESH_TOKEN_MAX_TTL_CAP_SECS
            );
        }

        if oauth.refresh_token_max_ttl_secs > REFRESH_TOKEN_MAX_TTL_CAP_SECS {
            anyhow::bail!(
                "auth.oauth.refresh_token_max_ttl_secs is {} seconds, which exceeds the 90-day \
                 hard cap ({} seconds). Pick a value <= 90 days; long-lived refresh tokens \
                 mostly indicate a misconfigured IdP, not a real session-length need.",
                oauth.refresh_token_max_ttl_secs,
                REFRESH_TOKEN_MAX_TTL_CAP_SECS
            );
        }

        if self.auth.mcp.is_enabled() && !oauth.is_enabled() {
            tracing::warn!(
                "auth.mcp is configured but auth.oauth is not -- the MCP gate pulls the issuer + \
                 JWKS from the OAuth discovery doc. MCP endpoint will stay disabled until \
                 [auth.oauth] is configured."
            );
        }

        // JWKS TTL floor: sub-minute values degrade to refetch-per-request
        // (self-DoS). Reject at startup rather than letting the cache clamp
        // it silently.
        const JWKS_TTL_FLOOR_SECS: u64 = 60;
        if self.auth.mcp.is_enabled() && self.auth.mcp.jwks_cache_ttl_secs < JWKS_TTL_FLOOR_SECS {
            anyhow::bail!(
                "auth.mcp.jwks_cache_ttl_secs is {} (below the {}s floor). \
                 Sub-minute TTLs cause refetch-per-validation against the IdP's JWKS \
                 endpoint and amplify any transient outage into 401s for every MCP request. \
                 Pick a value >= {}; defaults are fine for almost every deployment.",
                self.auth.mcp.jwks_cache_ttl_secs,
                JWKS_TTL_FLOOR_SECS,
                JWKS_TTL_FLOOR_SECS,
            );
        }

        if self.auth.mcp.cache_max_ttl_secs > BEARER_CACHE_MAX_TTL_CAP_SECS {
            anyhow::bail!(
                "auth.mcp.cache_max_ttl_secs is {}, which exceeds the {}s cap. \
                 Pick a value <= {}; longer ceilings let stale scope / audience changes \
                 at the IdP linger past the next rotation.",
                self.auth.mcp.cache_max_ttl_secs,
                BEARER_CACHE_MAX_TTL_CAP_SECS,
                BEARER_CACHE_MAX_TTL_CAP_SECS
            );
        }

        // The audience is both the token binding and the seed for the `/mcp`
        // origin allow-list; an unparseable one empties the latter, which reads
        // as "allow every origin".
        validate_absolute_http_url("auth.mcp.audience", self.auth.mcp.audience.as_deref())?;

        Ok(())
    }
}

/// Startup warnings for `[storage]` retention settings.
pub(super) fn retention_warnings(storage: &StorageConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    let resolved = storage.resolved_retention();

    if storage.retention_days == 0 && !storage.retention.all_set() {
        let mut unbounded: Vec<&str> = Category::ALL
            .into_iter()
            .filter(|&c| resolved.days(c).is_none())
            .map(Category::as_str)
            .collect();
        unbounded.extend([
            "sessions",
            "replays",
            "check-ins",
            "discard stats",
            "session aggregates",
        ]);
        warnings.push(format!(
            "storage.retention_days is 0: {} are never cleaned up",
            unbounded.join(", ")
        ));
    }

    let traces_outlive_errors = match (resolved.errors, resolved.traces) {
        (Some(errors), Some(traces)) => traces > errors,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if traces_outlive_errors {
        let fmt = |d: Option<u32>| d.map_or_else(|| "forever".to_string(), |d| format!("{d} days"));
        warnings.push(format!(
            "storage.retention keeps traces ({}) longer than errors ({}); spans are the largest \
             table, so this grows storage and the cost of every trace and retention scan",
            fmt(resolved.traces),
            fmt(resolved.errors)
        ));
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RetentionConfig;

    fn storage(retention_days: u32, retention: RetentionConfig) -> StorageConfig {
        StorageConfig {
            retention_days,
            retention,
            ..StorageConfig::default()
        }
    }

    fn with_admin_token(token: &str) -> Config {
        let mut cfg = Config::default();
        cfg.server.ingest_bind = "127.0.0.1:3001".into();
        cfg.server.admin_token = Some(secrecy::SecretString::from(token.to_owned()));
        cfg
    }

    #[test]
    fn admin_token_needs_32_characters() {
        let err = with_admin_token(&"a".repeat(31))
            .validate()
            .expect_err("31 characters is too short");
        let msg = err.to_string();
        assert!(msg.contains("at least 32 characters"), "{msg}");
        assert!(msg.contains("openssl rand -hex 32"), "{msg}");
        with_admin_token(&"a".repeat(32))
            .validate()
            .expect("32 characters is enough");
    }

    #[test]
    fn plain_http_mcp_urls_are_listed_only_with_mcp_enabled() {
        let mut cfg = Config::default();
        cfg.auth.mcp.introspection_url = Some("http://hydra:4445/admin/oauth2/introspect".into());
        cfg.auth.mcp.jwks_url = Some("http://127.0.0.1:4444/.well-known/jwks.json".into());
        assert!(cfg.plain_http_mcp_urls().is_empty(), "mcp disabled");

        cfg.auth.mcp.audience = Some("https://stackpit.example.com/mcp".into());
        assert_eq!(
            cfg.plain_http_mcp_urls(),
            [(
                "auth.mcp.introspection_url",
                "http://hydra:4445/admin/oauth2/introspect"
            )]
        );
    }

    #[test]
    fn insecure_cookie_setup_detection() {
        assert!(!Config::default().session_cookies_unsecured(), "no auth");

        let token = "a".repeat(32);
        assert!(with_admin_token(&token).session_cookies_unsecured());

        let mut http_external = with_admin_token(&token);
        http_external.server.external_url = Some("http://stackpit.example.com".into());
        assert!(http_external.session_cookies_unsecured());

        let mut https_external = with_admin_token(&token);
        https_external.server.external_url = Some("https://stackpit.example.com".into());
        assert!(!https_external.session_cookies_unsecured());

        let mut forced = with_admin_token(&token);
        forced.server.force_secure_cookies = true;
        assert!(!forced.session_cookies_unsecured());
    }

    #[test]
    fn retention_defaults_emit_no_warning() {
        assert!(retention_warnings(&StorageConfig::default()).is_empty());
    }

    #[test]
    fn retention_days_zero_warns_and_names_unbounded_data() {
        let w = retention_warnings(&storage(0, RetentionConfig::default()));
        assert_eq!(w.len(), 1, "{w:?}");
        for name in [
            "errors",
            "traces",
            "sessions",
            "replays",
            "check-ins",
            "discard stats",
            "session aggregates",
        ] {
            assert!(w[0].contains(name), "missing {name}: {}", w[0]);
        }
    }

    #[test]
    fn retention_days_zero_partial_categories_still_warns() {
        let w = retention_warnings(&storage(
            0,
            RetentionConfig {
                errors: Some(30),
                traces: Some(30),
                ..RetentionConfig::default()
            },
        ));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("logs"));
        assert!(!w[0].contains("errors"));
    }

    #[test]
    fn retention_days_zero_all_categories_set_no_warning() {
        let all = RetentionConfig {
            errors: Some(365),
            traces: Some(30),
            logs: Some(30),
            metrics: Some(365),
            releases: Some(365),
        };
        assert!(retention_warnings(&storage(0, all)).is_empty());
    }

    #[test]
    fn traces_longer_than_errors_warns() {
        let w = retention_warnings(&storage(
            90,
            RetentionConfig {
                traces: Some(180),
                ..RetentionConfig::default()
            },
        ));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("traces (180 days)") && w[0].contains("errors (90 days)"));
    }

    #[test]
    fn traces_forever_with_finite_errors_warns() {
        let w = retention_warnings(&storage(
            90,
            RetentionConfig {
                traces: Some(0),
                ..RetentionConfig::default()
            },
        ));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("traces (forever)"));
    }

    #[test]
    fn traces_not_longer_than_errors_no_warning() {
        let shorter = RetentionConfig {
            errors: Some(365),
            traces: Some(30),
            ..RetentionConfig::default()
        };
        assert!(retention_warnings(&storage(90, shorter)).is_empty());
        let errors_forever = RetentionConfig {
            errors: Some(0),
            traces: Some(30),
            ..RetentionConfig::default()
        };
        assert!(retention_warnings(&storage(90, errors_forever)).is_empty());
    }
}
