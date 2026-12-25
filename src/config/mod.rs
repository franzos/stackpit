use anyhow::Result;
use oidc_relying_party::algorithms::{SigningAlgorithm, ASYMMETRIC_ALGORITHMS};
use polymail::ProviderConfig;
use secrecy::SecretString;
use serde::Deserialize;
use std::path::Path;

mod retention;
pub(crate) mod url;
mod validate;

pub use retention::{Category, OverrideError, Resolved, RetentionConfig, MAX_OVERRIDE_DAYS};
pub use validate::MIN_SECRET_LEN;

pub const DEFAULT_CONFIG_PATH: &str = "stackpit.toml";

/// Treat a blank/whitespace TOML string as absent so `from_address = ""` reads
/// the same as omitting it (otherwise `lock` validation would accept an empty sender).
fn empty_string_as_none<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(de)?.filter(|s| !s.trim().is_empty()))
}

// No `derive(Debug)`: `EmailConfig` flattens polymail's `ProviderConfig`, whose
// `Debug` prints the provider token/password verbatim. Keeping `Config`
// non-Debug stops an accidental `{config:?}` from leaking the mail credential.
#[derive(Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub filter: FilterConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    /// Absent `[email]` section = no mail. When present, it must name a
    /// `provider` (polymail's `ProviderConfig` has no default credential).
    #[serde(default)]
    pub email: Option<EmailConfig>,
    #[serde(default)]
    pub auth: AuthConfig,
}

#[derive(Debug, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_ingest_bind")]
    pub ingest_bind: String,
    /// Public URL of the admin/UI surface. Used for OIDC redirect_uri,
    /// post-logout, cookie Secure-flag heuristics, and (when
    /// `external_ingest_url` is unset) as the DSN host.
    pub external_url: Option<String>,
    /// Public URL of the **ingest** surface. Only needed when ingest is
    /// reachable on a different host or port than the admin URL (e.g. local
    /// split-port dev, split deployments). Falls back to `external_url`, then
    /// `http://{ingest_bind}`. This is the host:port that ends up in every
    /// DSN.
    pub external_ingest_url: Option<String>,
    /// Shared token for the admin UI. If set, all admin routes require it
    /// via Bearer header or `stackpit_token` cookie.
    pub admin_token: Option<SecretString>,
    /// AES-256 master key (64 hex chars) for at-rest secret encryption.
    /// `STACKPIT_MASTER_KEY` env var overrides this.
    #[serde(default)]
    pub master_key: Option<SecretString>,
    /// Max request body size in bytes (applied after decompression).
    #[serde(default = "default_max_body_size")]
    pub max_body_size: usize,
    /// Max compressed request body size in bytes (applied before decompression).
    /// Defaults to max_body_size / 5 to guard against decompression bombs.
    pub max_compressed_body_size: Option<usize>,
    /// Force `Secure` on cookies regardless of `external_url` scheme. Set
    /// behind a TLS-terminating proxy when the local listener is plain HTTP.
    #[serde(default)]
    pub force_secure_cookies: bool,
    /// Explicit acknowledgement of no-auth on a loopback bind. Without
    /// `admin_token` and `[auth.oauth]`, startup refuses unless this is set
    /// AND the bind is loopback. `stackpit init` provisions an admin_token
    /// so first-run never needs this.
    #[serde(default)]
    pub no_auth_loopback_acknowledged: bool,
    /// Reverse-proxy peers (IPs or CIDR blocks) trusted to set
    /// X-Forwarded-For / X-Real-IP. Loopback is always trusted; add the
    /// proxy's address here when it reaches Stackpit over a non-loopback
    /// network (Docker bridge, k8s, separate LB host).
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct StorageConfig {
    #[serde(default = "default_db_path")]
    pub path: String,
    /// Full database URL (e.g. `sqlite:stackpit.db` or `postgres://...`).
    /// Takes precedence over `path` when set.
    pub database_url: Option<String>,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Concurrent ingest writer tasks (PostgreSQL only; SQLite always uses 1).
    #[serde(default = "default_ingest_writers")]
    pub ingest_writers: u32,
    /// Max events per ingest write transaction. Larger batches amortize
    /// commit/checkpoint cost under load (no latency cost when idle), at the
    /// price of a bigger all-or-nothing failure unit.
    #[serde(default = "default_ingest_batch_size")]
    pub ingest_batch_size: u32,
    #[serde(default)]
    pub retention: RetentionConfig,
}

#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationMode {
    #[default]
    Open,
    Closed,
}

#[derive(Debug, Deserialize)]
pub struct FilterConfig {
    #[serde(default)]
    pub mode: RegistrationMode,
    #[serde(default)]
    pub rate_limit: u32,
    #[serde(default)]
    pub excluded_environments: Vec<String>,
    #[serde(default)]
    pub blocked_user_agents: Vec<String>,
    #[serde(default = "default_max_projects")]
    pub max_projects: usize,
    #[serde(default = "default_max_native_orgs")]
    pub max_native_orgs_per_user: u32,
    /// Explicit acknowledgement of open registration on a non-loopback
    /// ingest bind with no global rate limit (unauthenticated remote
    /// storage exhaustion). Startup refuses that combination unless this
    /// is set.
    #[serde(default)]
    pub open_ingest_unlimited_acknowledged: bool,
}

// Manual (not derived) so an absent `[filter]` table and a missing config file
// get the real defaults. `#[derive(Default)]` would zero `max_projects` and
// `max_native_orgs_per_user`, ignoring the `#[serde(default = "...")]` field
// attributes -- and `max_projects = 0` rejects *all* ingest.
impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            mode: RegistrationMode::default(),
            rate_limit: 0,
            excluded_environments: Vec::new(),
            blocked_user_agents: Vec::new(),
            max_projects: default_max_projects(),
            max_native_orgs_per_user: default_max_native_orgs(),
            open_ingest_unlimited_acknowledged: false,
        }
    }
}

fn default_queue_retention_days() -> i64 {
    14
}

fn default_queue_max_per_integration() -> i64 {
    500
}

#[derive(Debug, Deserialize)]
pub struct NotificationsConfig {
    /// Max notifications per project per 60-second window. 0 = unlimited.
    #[serde(default)]
    pub rate_limit_per_project: u32,
    /// Max total notifications per 60-second window. 0 = unlimited.
    #[serde(default)]
    pub rate_limit_global: u32,
    /// Days a failed delivery is kept before the sweep drops it.
    #[serde(default = "default_queue_retention_days")]
    pub queue_retention_days: i64,
    /// Rows kept per integration; the oldest go first.
    #[serde(default = "default_queue_max_per_integration")]
    pub queue_max_per_integration: i64,
}

// Manual: `derive(Default)` ignores serde field defaults and would zero both queue bounds.
impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            rate_limit_per_project: 0,
            rate_limit_global: 0,
            queue_retention_days: default_queue_retention_days(),
            queue_max_per_integration: default_queue_max_per_integration(),
        }
    }
}

/// Instance mail settings. The transport + credential come from polymail's
/// flattened [`ProviderConfig`] (provider fields sit directly under `[email]`);
/// this wrapper adds the sender identity, an on/off switch, and the shared-mailer
/// lock.
///
/// No `derive(Debug)`: `ProviderConfig` prints the token/password verbatim, so
/// this struct (and the surrounding `Config`) stay non-Debug to keep the
/// credential out of any accidental log line.
#[derive(Deserialize)]
pub struct EmailConfig {
    /// Log-and-skip switch. Present-but-disabled sends nothing; omit the whole
    /// `[email]` section to leave mail unconfigured.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub from_address: Option<String>,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub from_name: Option<String>,
    /// Lock sender + provider to this config: integrations only pick recipients.
    #[serde(default)]
    pub lock: bool,
    /// Provider + credential (internally tagged on `provider`). Its fields
    /// (`token`/`api_key`, or `host`/`port`/`tls`/`user`/`pass` for smtp) sit
    /// directly under `[email]`.
    #[serde(flatten)]
    pub provider: ProviderConfig,
}

#[derive(Debug, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub oauth: OAuthConfig,
    #[serde(default)]
    pub mcp: McpConfig,
}

/// OIDC/OAuth2 client config (all optional; None disables OAuth).
#[derive(Debug, Default, Deserialize)]
pub struct OAuthConfig {
    pub issuer_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<SecretString>,
    pub redirect_uri: Option<String>,
    /// Post-logout redirect target. Must be registered on the OAuth2 client
    /// (Hydra enforces exact match). Unset → land on `/web/login`.
    pub post_logout_redirect_uri: Option<String>,
    /// Allow `post_logout_redirect_uri` on a different origin than
    /// `external_url`. Defaults `false` to block confused-deputy bounces
    /// via Hydra's `end_session_endpoint` query parameter.
    #[serde(default)]
    pub post_logout_allow_cross_origin: bool,
    /// Ceiling for back-channel revocation marker TTL (seconds). Must be
    /// at least Hydra's `lifespans.access_token` or markers time out while
    /// live tokens still claim the revoked sid/sub. Default 24h.
    #[serde(default = "default_access_token_max_ttl")]
    pub access_token_max_ttl_secs: u64,
    /// Ceiling for refresh-token revocation marker TTL (seconds). Must be
    /// at least Hydra's `lifespans.refresh_token` or a revoked grant can
    /// outlive the marker and get re-armed on replay. Hydra omits
    /// `refresh_token_exp`, so the operator pins it here. Default 14d;
    /// hard-capped at 90d.
    #[serde(default = "default_refresh_token_max_ttl")]
    pub refresh_token_max_ttl_secs: u64,
    /// Scopes requested at sign-in. Empty = `openid email profile`. List
    /// `offline_access` to get refresh tokens, `orgs` to receive Forseti's
    /// organization claim.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Extra `aud` values accepted on an ID token besides `client_id` (OIDC
    /// Core 3.1.3.7 step 3). Empty = only `client_id`.
    #[serde(default)]
    pub trusted_audiences: Vec<String>,
    /// Sent as the non-standard `audience` authorize param (Hydra/Forseti
    /// bind it into the access token's `aud`). The provider accepts only a
    /// value already registered on the client; a new resource is requested
    /// with RFC 8707 `resource=`. Empty = omit.
    #[serde(default)]
    pub web_audience: String,
    /// Forseti org to scope logins into: appended as the `organization_id`
    /// authorize param (id or slug). Empty = omit.
    #[serde(default)]
    pub organization_id: Option<String>,
    /// `true` = fail startup on discovery failure. `false` = log + fall back
    /// to admin-token-only.
    #[serde(default)]
    pub required: bool,
    /// Opt in to startup proceeding when the IdP discovery doc omits
    /// `end_session_endpoint` (OIDC RP-Initiated Logout 1.0 §3). Without
    /// this, `required = true` refuses to start and `required = false` warns
    /// every boot. Set to silence the warning on IdPs without RP-initiated
    /// logout (Stackpit-only logout; the IdP session survives).
    #[serde(default)]
    pub allow_local_only_logout: bool,
    /// Override the token-endpoint client-auth method. Unset = negotiate from
    /// discovery (prefers client_secret_basic). Accepts `client_secret_basic`
    /// (alias `basic`) or `client_secret_post` (alias `post`).
    pub token_endpoint_auth_method: Option<String>,
    /// JWA names accepted on ID, logout and MCP tokens. Empty = the IdP's list minus ES256 and EdDSA.
    #[serde(default)]
    pub signing_algorithms: Vec<String>,
    /// Absolute browser-session lifetime (seconds), counted from login. A
    /// token refresh does not extend it; past this age the user logs in
    /// again, which also re-reads the IdP's org claims. `0` disables. Default 30d.
    #[serde(default = "default_session_max_ttl")]
    pub session_max_ttl_secs: u64,
    /// Idle browser-session lifetime (seconds), counted from the last
    /// request. `0` disables. Default 7d.
    #[serde(default = "default_session_idle_ttl")]
    pub session_idle_ttl_secs: u64,
}

fn default_access_token_max_ttl() -> u64 {
    24 * 3600
}

fn default_session_max_ttl() -> u64 {
    30 * 24 * 3600
}

fn default_session_idle_ttl() -> u64 {
    7 * 24 * 3600
}

fn default_refresh_token_max_ttl() -> u64 {
    14 * 24 * 3600
}

/// MCP bearer-auth config. `audience = None` disables MCP. Requires
/// `[auth.oauth]`; the dispatcher pulls the issuer from there.
///
/// Accepts JWTs signed with an algorithm the IdP's discovery advertises,
/// verified against its JWKS; opaque tokens fall through to introspection.
#[derive(Debug, Deserialize)]
pub struct McpConfig {
    pub audience: Option<String>,
    /// Falls back to discovery's `introspection_endpoint` when unset.
    pub introspection_url: Option<String>,
    /// JWKS endpoint override (rare; for mirror/proxy scenarios).
    pub jwks_url: Option<String>,
    /// JWKS cache TTL (seconds). Default 24h. Refetches on `kid` miss regardless.
    #[serde(default = "default_jwks_cache_ttl")]
    pub jwks_cache_ttl_secs: u64,
    /// Basic-auth for the introspection POST. Required against Hydra's
    /// public `/oauth2/introspect`.
    pub introspection_client_id: Option<String>,
    pub introspection_client_secret: Option<SecretString>,
    /// Positive-cache TTL (seconds). Keyed on SHA-256(token); only accepted
    /// tokens are stored, capped at `min(ttl, exp-now)`. `0` disables. Default 60.
    #[serde(default = "default_introspection_cache_ttl")]
    pub introspection_cache_ttl_secs: u64,
    /// Hard ceiling on any cached bearer entry's TTL (seconds). `0`
    /// disables; startup rejects values above 300.
    #[serde(default = "default_bearer_cache_max_ttl")]
    pub cache_max_ttl_secs: u64,
    /// Browser origins allowed to call `/mcp`, on top of `server.external_url`
    /// and the audience. A request carrying any other `Origin` gets 403.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

const DEFAULT_BIND: &str = "127.0.0.1:3000";
const DEFAULT_INGEST_BIND: &str = "0.0.0.0:3001";
const DEFAULT_DB_PATH: &str = "stackpit.db";
const DEFAULT_RETENTION_DAYS: u32 = 90;
const DEFAULT_MAX_PROJECTS: usize = 1000;
const DEFAULT_MAX_BODY_SIZE: usize = 10 * 1024 * 1024; // 10MB

fn default_true() -> bool {
    true
}
fn default_bind() -> String {
    DEFAULT_BIND.to_string()
}
fn default_ingest_bind() -> String {
    DEFAULT_INGEST_BIND.to_string()
}
fn default_db_path() -> String {
    DEFAULT_DB_PATH.to_string()
}
fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}
fn default_ingest_writers() -> u32 {
    1
}
fn default_ingest_batch_size() -> u32 {
    2000
}
fn default_max_projects() -> usize {
    DEFAULT_MAX_PROJECTS
}
fn default_max_native_orgs() -> u32 {
    10
}
fn default_max_body_size() -> usize {
    DEFAULT_MAX_BODY_SIZE
}
fn default_introspection_cache_ttl() -> u64 {
    60
}
fn default_jwks_cache_ttl() -> u64 {
    24 * 3600
}
fn default_bearer_cache_max_ttl() -> u64 {
    30
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            audience: None,
            introspection_url: None,
            jwks_url: None,
            jwks_cache_ttl_secs: default_jwks_cache_ttl(),
            introspection_client_id: None,
            introspection_client_secret: None,
            introspection_cache_ttl_secs: default_introspection_cache_ttl(),
            cache_max_ttl_secs: default_bearer_cache_max_ttl(),
            allowed_origins: Vec::new(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_string(),
            ingest_bind: DEFAULT_INGEST_BIND.to_string(),
            external_url: None,
            external_ingest_url: None,
            admin_token: None,
            master_key: None,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            max_compressed_body_size: None,
            force_secure_cookies: false,
            no_auth_loopback_acknowledged: false,
            trusted_proxies: Vec::new(),
        }
    }
}

impl ServerConfig {
    /// Effective compressed body limit: explicit value or max_body_size / 5.
    pub fn compressed_body_limit(&self) -> usize {
        self.max_compressed_body_size
            .unwrap_or(self.max_body_size / 5)
    }

    /// The base URL for DSN strings: prefer `external_ingest_url`, then
    /// `external_url`, then the raw `ingest_bind`. Keeping the precedence
    /// here means SDKs always get a URL that hits the ingest listener.
    pub fn dsn_base(&self) -> String {
        if let Some(url) = &self.external_ingest_url {
            return url.trim_end_matches('/').to_string();
        }
        match &self.external_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => format!("http://{}", self.ingest_bind),
        }
    }

    /// Base URL for links into the admin/web UI (notification emails, etc.).
    /// Prefers the public `external_url`; falls back to the raw admin `bind` so
    /// links are still clickable on a local/dev instance.
    pub fn web_base(&self) -> String {
        match &self.external_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => format!("http://{}", self.bind),
        }
    }

    /// Assembles a full DSN from a public key and project ID.
    pub fn build_dsn(&self, public_key: &str, project_id: u64) -> String {
        let base = self.dsn_base();
        let (scheme, host) = base.split_once("://").unwrap_or(("http", &base));
        format!("{scheme}://{public_key}@{host}/{project_id}")
    }

    /// Canonical Secure-cookie check. Call from every cookie-setting path.
    pub fn cookies_should_be_secure(&self) -> bool {
        self.force_secure_cookies
            || self
                .external_url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://"))
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: DEFAULT_DB_PATH.to_string(),
            database_url: None,
            retention_days: DEFAULT_RETENTION_DAYS,
            ingest_writers: default_ingest_writers(),
            ingest_batch_size: default_ingest_batch_size(),
            retention: RetentionConfig::default(),
        }
    }
}

impl StorageConfig {
    /// Unset categories fall back to `retention_days`; 0 becomes `None` (forever).
    pub fn resolved_retention(&self) -> Resolved {
        let days = |v: Option<u32>| Some(v.unwrap_or(self.retention_days)).filter(|&d| d != 0);
        let r = &self.retention;
        Resolved {
            base: days(None),
            errors: days(r.errors),
            traces: days(r.traces),
            logs: days(r.logs),
            metrics: days(r.metrics),
            releases: days(r.releases),
        }
    }

    /// Resolve the database URL: `database_url` takes precedence, otherwise
    /// the `path` field is converted to a `sqlite:` URL.
    pub fn database_url(&self) -> String {
        crate::db::pool::resolve_database_url(self.database_url.as_deref(), &self.path)
    }
}

impl OAuthConfig {
    /// OAuth is considered enabled iff every required field is set.
    pub fn is_enabled(&self) -> bool {
        self.issuer_url.is_some()
            && self.client_id.is_some()
            && self.client_secret.is_some()
            && self.redirect_uri.is_some()
    }

    /// True if at least one field is set; used to detect partial config.
    pub fn is_partially_configured(&self) -> bool {
        self.issuer_url.is_some()
            || self.client_id.is_some()
            || self.client_secret.is_some()
            || self.redirect_uri.is_some()
    }

    /// `signing_algorithms` parsed; `None` when unset.
    pub fn signing_algorithms(&self) -> Result<Option<Vec<SigningAlgorithm>>> {
        if self.signing_algorithms.is_empty() {
            return Ok(None);
        }
        self.signing_algorithms
            .iter()
            .map(|name| {
                ASYMMETRIC_ALGORITHMS
                    .iter()
                    .copied()
                    .find(|alg| alg.name() == name.trim())
                    .ok_or_else(|| {
                        let supported: Vec<&str> =
                            ASYMMETRIC_ALGORITHMS.iter().map(|a| a.name()).collect();
                        anyhow::anyhow!(
                            "auth.oauth.signing_algorithms '{}' is not supported; use any of {}",
                            name.trim(),
                            supported.join(", ")
                        )
                    })
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }
}

impl McpConfig {
    /// MCP gate is "configured" when an audience is set. Reachability is
    /// validated separately at startup.
    pub fn is_enabled(&self) -> bool {
        self.audience.is_some()
    }

    /// Clamped at 10m: revocation latency matters more than a few cache hits.
    pub fn effective_cache_ttl_secs(&self) -> u64 {
        const MAX_TTL_SECS: u64 = 600;
        self.introspection_cache_ttl_secs.min(MAX_TTL_SECS)
    }
}

impl Config {
    /// Open registration + non-loopback ingest + no global rate limit =
    /// unauthenticated remote storage exhaustion; refuse without an explicit ack.
    /// Reads `filter.rate_limit` directly -- the same value the filter engine
    /// uses as its global limit.
    pub(crate) fn validate_ingest_exposure(&self) -> Result<()> {
        if self.filter.mode != RegistrationMode::Open || self.filter.rate_limit != 0 {
            return Ok(());
        }
        let ingest_loopback = self
            .server
            .ingest_bind
            .parse::<std::net::SocketAddr>()
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false);
        if ingest_loopback {
            return Ok(());
        }
        if !self.filter.open_ingest_unlimited_acknowledged {
            anyhow::bail!(
                "filter.mode = \"open\" with non-loopback server.ingest_bind '{}' and \
                 filter.rate_limit = 0 (unlimited): anyone who can reach the ingest port \
                 can auto-register projects and fill the disk. Set `filter.rate_limit` to \
                 a per-minute cap, set `filter.mode = \"closed\"`, or acknowledge with \
                 `filter.open_ingest_unlimited_acknowledged = true`.",
                self.server.ingest_bind
            );
        }
        tracing::warn!(
            "open registration with unlimited ingest on non-loopback bind acknowledged via \
             filter.open_ingest_unlimited_acknowledged"
        );
        Ok(())
    }

    pub fn load(path: &Path, explicit: bool) -> Result<Self> {
        if path.exists() {
            let contents = std::fs::read_to_string(path)?;
            Ok(toml::from_str(&contents)?)
        } else if explicit {
            anyhow::bail!(
                "config file '{}' not found (explicitly requested via --config)",
                path.display()
            );
        } else {
            tracing::info!(
                "config file not found at {}, using defaults",
                path.display()
            );
            Ok(Self::default())
        }
    }
}

/// The config holds the admin token, the master key and the OAuth client
/// secret, so anything readable beyond its owner is a leak. Warn, never refuse
/// and never chmod on the operator's behalf.
#[cfg(unix)]
pub fn warn_if_group_or_world_readable(path: &Path) {
    if let Some(mode) = leaky_config_mode(path) {
        tracing::warn!(
            "config file {} is mode {:04o}, readable beyond its owner; it holds \
             server.admin_token, server.master_key and the OAuth client secret. \
             Run: chmod 600 {}",
            path.display(),
            mode,
            path.display()
        );
    }
}

/// `Some(mode)` when `path` is a regular file whose permissions grant group or
/// other any access. `None` for anything else, including unreadable paths.
#[cfg(unix)]
fn leaky_config_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;

    let meta = std::fs::metadata(path).ok()?;
    let mode = meta.permissions().mode() & 0o777;
    (meta.is_file() && mode & 0o077 != 0).then_some(mode)
}

#[cfg(not(unix))]
pub fn warn_if_group_or_world_readable(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_oauth_enabled() -> Config {
        Config {
            server: ServerConfig {
                bind: "127.0.0.1:3000".to_string(),
                ingest_bind: "127.0.0.1:3001".to_string(),
                ..ServerConfig::default()
            },
            storage: StorageConfig::default(),
            filter: FilterConfig::default(),
            notifications: NotificationsConfig::default(),
            email: None,
            auth: AuthConfig {
                oauth: OAuthConfig {
                    issuer_url: Some("https://idp.example.com".to_string()),
                    client_id: Some("stackpit".to_string()),
                    client_secret: Some(SecretString::from("secret-value")),
                    redirect_uri: Some(
                        "https://stackpit.example.com/web/auth/callback".to_string(),
                    ),
                    refresh_token_max_ttl_secs: default_refresh_token_max_ttl(),
                    access_token_max_ttl_secs: default_access_token_max_ttl(),
                    session_max_ttl_secs: default_session_max_ttl(),
                    session_idle_ttl_secs: default_session_idle_ttl(),
                    ..OAuthConfig::default()
                },
                mcp: McpConfig::default(),
            },
        }
    }

    #[test]
    fn the_queue_bounds_reject_the_value_that_would_empty_the_queue() {
        let cfg = loopback_oauth_enabled();
        cfg.validate().expect("the defaults (14 and 500) validate");

        for value in [0, -1] {
            let mut cfg = loopback_oauth_enabled();
            cfg.notifications.queue_retention_days = value;
            let msg = format!("{:#}", cfg.validate().expect_err("must be rejected"));
            assert!(
                msg.contains("notifications.queue_retention_days"),
                "the error must name the field; got: {msg}"
            );

            let mut cfg = loopback_oauth_enabled();
            cfg.notifications.queue_max_per_integration = value;
            let msg = format!("{:#}", cfg.validate().expect_err("must be rejected"));
            assert!(
                msg.contains("notifications.queue_max_per_integration"),
                "the error must name the field; got: {msg}"
            );
        }
    }

    #[test]
    fn refresh_ttl_default_is_fourteen_days() {
        let cfg: OAuthConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.refresh_token_max_ttl_secs, 14 * 24 * 3600);
    }

    #[test]
    fn session_ttl_defaults_are_thirty_days_absolute_and_seven_days_idle() {
        let cfg: OAuthConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.session_max_ttl_secs, 30 * 24 * 3600);
        assert_eq!(cfg.session_idle_ttl_secs, 7 * 24 * 3600);
        let with_section: Config = toml::from_str("[auth.oauth]\n").unwrap();
        assert_eq!(with_section.auth.oauth.session_max_ttl_secs, 30 * 24 * 3600);
        assert_eq!(with_section.auth.oauth.session_idle_ttl_secs, 7 * 24 * 3600);
    }

    #[test]
    fn refresh_ttl_at_ninety_days_validates() {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.refresh_token_max_ttl_secs = 90 * 24 * 3600;
        cfg.validate().expect("90d should validate");
    }

    #[test]
    fn refresh_ttl_zero_rejected() {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.refresh_token_max_ttl_secs = 0;
        let err = cfg.validate().expect_err("0 must be rejected");
        assert!(format!("{err:#}").contains("is 0"));
    }

    #[test]
    fn refresh_ttl_above_ninety_days_rejected() {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.refresh_token_max_ttl_secs = 91 * 24 * 3600;
        let err = cfg.validate().expect_err("91d must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("90-day"),
            "error should mention the cap; got: {msg}"
        );
    }

    #[test]
    fn token_endpoint_auth_method_accepts_the_four_spellings_and_rejects_others() {
        for ok in [
            "client_secret_basic",
            "basic",
            " Client_Secret_Post ",
            "post",
        ] {
            let mut cfg = loopback_oauth_enabled();
            cfg.auth.oauth.token_endpoint_auth_method = Some(ok.to_string());
            cfg.validate().unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.token_endpoint_auth_method = Some("private_key_jwt".to_string());
        let msg = format!("{:#}", cfg.validate().expect_err("must be rejected"));
        assert_eq!(
            msg,
            "auth.oauth.token_endpoint_auth_method 'private_key_jwt' is not supported; \
             use client_secret_basic or client_secret_post"
        );
    }

    #[test]
    fn signing_algorithms_parse_and_default_to_unset() {
        let unset: Config = toml::from_str("[auth.oauth]\n").unwrap();
        assert_eq!(unset.auth.oauth.signing_algorithms().unwrap(), None);

        let pinned: Config = toml::from_str(
            "[auth.oauth]\nsigning_algorithms = [\"RS256\", \"PS256\", \"ES384\"]\n",
        )
        .unwrap();
        assert_eq!(
            pinned.auth.oauth.signing_algorithms().unwrap(),
            Some(vec![
                SigningAlgorithm::Rs256,
                SigningAlgorithm::Ps256,
                SigningAlgorithm::Es384
            ])
        );
    }

    #[test]
    fn signing_algorithms_reject_unknown_names() {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.signing_algorithms = vec!["RS256".to_string(), "HS256".to_string()];
        let msg = format!("{:#}", cfg.validate().expect_err("must be rejected"));
        assert_eq!(
            msg,
            "auth.oauth.signing_algorithms 'HS256' is not supported; use any of \
             RS256, RS384, RS512, PS256, PS384, PS512, ES256, ES384, EdDSA"
        );
    }

    fn no_auth_config(bind: &str, ack: bool) -> Config {
        Config {
            server: ServerConfig {
                bind: bind.to_string(),
                ingest_bind: "127.0.0.1:3001".to_string(),
                admin_token: None,
                no_auth_loopback_acknowledged: ack,
                ..ServerConfig::default()
            },
            storage: StorageConfig::default(),
            filter: FilterConfig::default(),
            notifications: NotificationsConfig::default(),
            email: None,
            auth: AuthConfig::default(),
        }
    }

    #[test]
    fn no_auth_non_loopback_rejected() {
        let cfg = no_auth_config("0.0.0.0:3000", false);
        let err = cfg.validate().expect_err("non-loopback no-auth must fail");
        assert!(format!("{err:#}").contains("no auth mode configured"));
    }

    #[test]
    fn no_auth_loopback_without_ack_rejected() {
        let cfg = no_auth_config("127.0.0.1:3000", false);
        let err = cfg
            .validate()
            .expect_err("loopback no-auth without ack must fail");
        assert!(format!("{err:#}").contains("no_auth_loopback_acknowledged"));
    }

    #[test]
    fn no_auth_loopback_with_ack_ok() {
        let cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.validate()
            .expect("loopback no-auth with explicit ack should validate");
    }

    #[test]
    fn web_audience_is_optional() {
        let cfg = loopback_oauth_enabled();
        assert!(cfg.auth.oauth.web_audience.is_empty());
        cfg.validate().expect("no audience is a valid web config");
    }

    fn loopback_mcp_enabled(audience: &str) -> Config {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.mcp.audience = Some(audience.to_string());
        cfg.auth.mcp.jwks_cache_ttl_secs = default_jwks_cache_ttl();
        cfg
    }

    // An unparseable audience seeds an empty `/mcp` origin allow-list, which
    // reads as "allow every origin".
    #[test]
    fn an_mcp_audience_that_is_not_an_absolute_url_is_rejected() {
        for audience in ["", "stackpit-mcp", "//stackpit.example.com/mcp"] {
            let err = loopback_mcp_enabled(audience)
                .validate()
                .expect_err("a non-URL MCP audience must fail");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("auth.mcp.audience"),
                "error should name the field; got: {msg}"
            );
        }
    }

    #[test]
    fn an_absolute_mcp_audience_validates() {
        loopback_mcp_enabled("https://stackpit.example.com/mcp")
            .validate()
            .expect("an absolute https audience passes");
    }

    #[test]
    fn populated_web_audience_validates() {
        let mut cfg = loopback_oauth_enabled();
        cfg.auth.oauth.web_audience = "stackpit-web".to_string();
        cfg.validate().expect("populated audience should pass");
    }

    #[test]
    fn post_logout_same_origin_validates() {
        let mut cfg = loopback_oauth_enabled();
        cfg.server.external_url = Some("https://stackpit.example.com".to_string());
        cfg.auth.oauth.post_logout_redirect_uri =
            Some("https://stackpit.example.com/web/login".to_string());
        cfg.validate().expect("same-origin post-logout should pass");
    }

    #[test]
    fn post_logout_cross_origin_without_flag_rejected() {
        let mut cfg = loopback_oauth_enabled();
        cfg.server.external_url = Some("https://stackpit.example.com".to_string());
        cfg.auth.oauth.post_logout_redirect_uri =
            Some("https://other.example.com/landing".to_string());
        let err = cfg
            .validate()
            .expect_err("cross-origin without opt-in must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("post_logout_allow_cross_origin"),
            "error should point at the flag; got: {msg}"
        );
    }

    #[test]
    fn post_logout_cross_origin_with_flag_validates() {
        let mut cfg = loopback_oauth_enabled();
        cfg.server.external_url = Some("https://stackpit.example.com".to_string());
        cfg.auth.oauth.post_logout_redirect_uri =
            Some("https://other.example.com/landing".to_string());
        cfg.auth.oauth.post_logout_allow_cross_origin = true;
        cfg.validate()
            .expect("cross-origin with explicit opt-in should pass");
    }

    #[test]
    fn post_logout_same_origin_with_flag_still_validates() {
        // Same-origin: the flag is irrelevant either way.
        let mut cfg = loopback_oauth_enabled();
        cfg.server.external_url = Some("https://stackpit.example.com".to_string());
        cfg.auth.oauth.post_logout_redirect_uri =
            Some("https://stackpit.example.com/web/login".to_string());
        cfg.auth.oauth.post_logout_allow_cross_origin = true;
        cfg.validate()
            .expect("same-origin with flag set should still pass");
    }

    #[test]
    fn trusted_proxies_malformed_rejected() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.server.trusted_proxies = vec!["not-a-cidr".to_string()];
        let err = cfg
            .validate()
            .expect_err("malformed trusted_proxies must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("trusted_proxies"),
            "error should mention the key; got: {msg}"
        );
    }

    #[test]
    fn trusted_proxies_valid_entries_pass() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.server.trusted_proxies = vec![
            "10.0.0.5".to_string(),
            "172.16.0.0/12".to_string(),
            "2001:db8::/32".to_string(),
        ];
        cfg.validate().expect("valid trusted_proxies should pass");
    }

    #[test]
    fn filter_defaults_hold_when_section_absent() {
        // Regression: an absent [filter] table (and a missing config file) must
        // yield the documented defaults, not 0 -- max_projects = 0 rejects all
        // ingest. Guards against re-deriving Default on FilterConfig.
        let from_empty: Config = toml::from_str("").unwrap();
        assert_eq!(from_empty.filter.max_projects, DEFAULT_MAX_PROJECTS);
        assert_eq!(from_empty.filter.max_native_orgs_per_user, 10);
        assert_eq!(FilterConfig::default().max_projects, DEFAULT_MAX_PROJECTS);
        assert_eq!(Config::default().filter.max_projects, DEFAULT_MAX_PROJECTS);
    }

    #[test]
    fn mcp_ttl_defaults_hold_when_table_absent() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.auth.mcp.jwks_cache_ttl_secs, 86400);
        assert_eq!(cfg.auth.mcp.introspection_cache_ttl_secs, 60);
        assert_eq!(cfg.auth.mcp.cache_max_ttl_secs, 30);
    }

    #[test]
    fn retention_defaults_hold_when_table_absent() {
        let from_empty: Config = toml::from_str("").unwrap();
        let only_storage: Config = toml::from_str("[storage]\npath = \"x.db\"\n").unwrap();
        let missing_file = Config::load(Path::new("/nonexistent/stackpit.toml"), false).unwrap();
        for cfg in [
            &from_empty,
            &only_storage,
            &missing_file,
            &Config::default(),
        ] {
            assert_eq!(cfg.storage.retention, RetentionConfig::default());
            assert_eq!(cfg.storage.retention_days, DEFAULT_RETENTION_DAYS);
            assert_eq!(DEFAULT_RETENTION_DAYS, 90);
            assert_eq!(cfg.storage.resolved_retention(), Resolved::uniform(90));
        }
    }

    #[test]
    fn retention_partial_table_falls_back_to_retention_days() {
        let cfg: Config = toml::from_str(
            r"
            [storage]
            retention_days = 60

            [storage.retention]
            traces = 14
            metrics = 0
            ",
        )
        .unwrap();
        let r = cfg.storage.resolved_retention();
        assert_eq!(r.base, Some(60));
        assert_eq!(r.errors, Some(60));
        assert_eq!(r.traces, Some(14));
        assert_eq!(r.logs, Some(60));
        assert_eq!(r.metrics, None);
        assert_eq!(r.releases, Some(60));
        assert!(!r.events_uniform());
    }

    #[test]
    fn retention_only_retention_days_is_events_uniform() {
        let cfg: Config = toml::from_str("[storage]\nretention_days = 30\n").unwrap();
        let r = cfg.storage.resolved_retention();
        assert_eq!(r, Resolved::uniform(30));
        assert!(r.events_uniform());
    }

    #[test]
    fn retention_days_zero_resolves_unset_to_forever() {
        let cfg: Config = toml::from_str(
            r"
            [storage]
            retention_days = 0

            [storage.retention]
            errors = 365
            ",
        )
        .unwrap();
        let r = cfg.storage.resolved_retention();
        assert_eq!(r.base, None);
        assert_eq!(r.errors, Some(365));
        assert_eq!(r.traces, None);
        assert_eq!(r.releases, None);
    }

    #[test]
    fn retention_rejects_negative_days() {
        let res: Result<Config, _> = toml::from_str("[storage.retention]\nerrors = -1\n");
        assert!(res.is_err());
    }

    use polymail::provider::smtp::SmtpTls;

    fn smtp_email(tls: SmtpTls, user: Option<&str>) -> EmailConfig {
        EmailConfig {
            enabled: true,
            from_address: Some("alerts@example.com".to_string()),
            from_name: None,
            lock: false,
            provider: ProviderConfig::Smtp {
                host: "localhost".into(),
                port: None,
                tls,
                user: user.map(String::from),
                pass: user.map(|_| "pass".into()),
            },
        }
    }

    #[test]
    fn email_absent_section_is_none() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.email.is_none());
    }

    #[test]
    fn email_api_provider_flattens_under_section() {
        let cfg: Config = toml::from_str(
            r#"
            [email]
            from_address = "no-reply@example.com"
            from_name = "Example"
            provider = "lettermint"
            token = "lm-token"
            "#,
        )
        .unwrap();
        let email = cfg.email.expect("[email] present");
        assert!(email.enabled, "enabled defaults to true");
        assert_eq!(email.from_address.as_deref(), Some("no-reply@example.com"));
        match email.provider {
            ProviderConfig::Lettermint { token } => assert_eq!(token, "lm-token"),
            other => panic!("expected lettermint, got {other:?}"),
        }
    }

    #[test]
    fn email_smtp_provider_flattens_with_renamed_fields() {
        // The renamed flat schema: [email.smtp] collapsed into [email],
        // user/pass (not username/password), start_tls (not starttls).
        let cfg: Config = toml::from_str(
            r#"
            [email]
            from_address = "alerts@example.test"
            provider = "smtp"
            host = "127.0.0.1"
            port = 587
            tls = "start_tls"
            user = "relay"
            pass = "secret"
            "#,
        )
        .unwrap();
        match cfg.email.expect("[email] present").provider {
            ProviderConfig::Smtp {
                host,
                port,
                tls,
                user,
                pass,
            } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, Some(587));
                assert_eq!(tls, SmtpTls::StartTls);
                assert_eq!(user.as_deref(), Some("relay"));
                assert_eq!(pass.as_deref(), Some("secret"));
            }
            other => panic!("expected smtp, got {other:?}"),
        }
    }

    #[test]
    fn locked_api_provider_without_token_rejected() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.email = Some(EmailConfig {
            enabled: true,
            from_address: Some("alerts@example.com".to_string()),
            from_name: None,
            lock: true,
            provider: ProviderConfig::Postmark { token: "".into() },
        });
        let err = cfg
            .validate()
            .expect_err("locked API provider with a blank token must fail");
        assert!(
            format!("{err:#}").contains("token"),
            "error should mention the missing token; got: {err:#}"
        );
    }

    #[test]
    fn locked_without_from_rejected() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.email = Some(EmailConfig {
            enabled: true,
            from_address: None,
            from_name: None,
            lock: true,
            provider: ProviderConfig::Postmark { token: "pm".into() },
        });
        let err = cfg
            .validate()
            .expect_err("locked mailer without a sender must fail");
        assert!(
            format!("{err:#}").contains("from_address"),
            "error should mention from_address; got: {err:#}"
        );
    }

    #[test]
    fn smtp_lock_with_sender_validates() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        let mut email = smtp_email(SmtpTls::Implicit, None);
        email.lock = true;
        cfg.email = Some(email);
        cfg.validate()
            .expect("locked smtp with host + sender should pass");
    }

    #[test]
    fn smtp_username_over_plaintext_rejected() {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.email = Some(smtp_email(SmtpTls::None, Some("user")));
        let err = cfg
            .validate()
            .expect_err("credentials over plaintext smtp must fail");
        assert!(
            format!("{err:#}").contains("plaintext"),
            "error should mention plaintext; got: {err:#}"
        );
    }

    fn open_ingest_config(ingest_bind: &str, rate_limit: u32, ack: bool) -> Config {
        let mut cfg = no_auth_config("127.0.0.1:3000", true);
        cfg.server.ingest_bind = ingest_bind.to_string();
        cfg.filter.rate_limit = rate_limit;
        cfg.filter.open_ingest_unlimited_acknowledged = ack;
        cfg
    }

    #[test]
    fn open_unlimited_non_loopback_ingest_rejected() {
        let cfg = open_ingest_config("0.0.0.0:3001", 0, false);
        let err = cfg
            .validate()
            .expect_err("open mode + non-loopback ingest + unlimited must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("open_ingest_unlimited_acknowledged"),
            "error should point at the ack flag; got: {msg}"
        );
        assert!(
            msg.contains("rate_limit") && msg.contains("closed"),
            "error should name the other two ways out; got: {msg}"
        );
    }

    #[test]
    fn open_unlimited_non_loopback_ingest_with_ack_ok() {
        let cfg = open_ingest_config("0.0.0.0:3001", 0, true);
        cfg.validate().expect("explicit ack should validate");
    }

    #[test]
    fn open_rate_limited_non_loopback_ingest_ok() {
        let cfg = open_ingest_config("0.0.0.0:3001", 300, false);
        cfg.validate()
            .expect("a global rate_limit should validate without the ack");
    }

    #[test]
    fn open_unlimited_loopback_ingest_ok() {
        let cfg = open_ingest_config("127.0.0.1:3001", 0, false);
        cfg.validate().expect("loopback ingest needs no ack");
    }

    #[test]
    fn closed_mode_unlimited_non_loopback_ingest_ok() {
        let mut cfg = open_ingest_config("0.0.0.0:3001", 0, false);
        cfg.filter.mode = RegistrationMode::Closed;
        cfg.validate().expect("closed mode needs no ack");
    }

    #[test]
    fn non_loopback_with_ack_still_rejected() {
        // Ack alone doesn't unlock non-loopback. Belt-and-suspenders against
        // an operator who flips the flag and forgets to bind to loopback.
        let cfg = no_auth_config("0.0.0.0:3000", true);
        let err = cfg
            .validate()
            .expect_err("ack on non-loopback must still fail");
        assert!(format!("{err:#}").contains("no auth mode configured"));
    }

    #[cfg(unix)]
    #[test]
    fn only_group_or_world_readable_config_files_are_flagged() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("stackpit-cfgperm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, b"").unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(leaky_config_mode(&path), None);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(leaky_config_mode(&path), Some(0o644));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(leaky_config_mode(&path), Some(0o640));

        assert_eq!(leaky_config_mode(&dir.join("absent.toml")), None);
        assert_eq!(leaky_config_mode(&dir), None, "directories are not configs");

        warn_if_group_or_world_readable(&dir.join("absent.toml"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
