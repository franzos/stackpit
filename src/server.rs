use crate::api;
use crate::config::{Config, MIN_SECRET_LEN};
use crate::db::{self, DbPool};
use crate::endpoints;
use crate::filter::FilterEngine;
use crate::html;
use crate::ingest::auth::{AuthCache, NegativeAuthCache, ProjectCountCache};
use crate::ingest::failure_limiter::{new_failure_limiter, SharedFailureLimiter};
use crate::ingest::models::{new_errored_sessions, ErroredSessions};
use crate::mcp::{GateSpec, McpRuntime};
use crate::middleware;
use crate::oidc::client::OidcClient;
use crate::oidc::discovery::{OidcReady, OidcSlot};
use crate::queries::filters::load_filter_data;
use crate::util::crypto::SecretEncryptor;
use crate::util::stats::{DiscardStats, IngestStats};
use crate::writer::{self, WriterHandle};
use anyhow::{Context, Result};
use axum::extract::Request;
use axum::routing::get;
use axum::{Router, ServiceExt};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::normalize_path::NormalizePath;
use tower_http::timeout::TimeoutLayer;

/// Artifact-bundle uploads can be large; cap both the extractor (`DefaultBodyLimit`)
/// and the transport reader (`RequestBodyLimitLayer`) at the same ceiling.
const ARTIFACT_BUNDLE_BODY_LIMIT: usize = 64 * 1024 * 1024;

/// Shared application state. The `ReadPool` extractor is an ergonomic shortcut
/// that clones the read pool; it does not narrow access at the type level
/// (it yields the same `DbPool` as the write pools).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub writer: WriterHandle,
    pub pool: DbPool,
    /// Shares the writer actor's pool so admin direct-writes serialise against
    /// the actor on the SQLite write lock (single connection).
    pub writer_pool: DbPool,
    /// Grant-vault writes from the web auth middleware (per request).
    pub auth_pool: DbPool,
    pub sourcemap_pool: DbPool,
    pub filter_engine: Arc<FilterEngine>,
    pub discard_stats: Arc<DiscardStats>,
    pub auth_cache: AuthCache,
    /// Definitive-denial cache in front of the DB for the unknown-key path.
    pub negative_auth_cache: NegativeAuthCache,
    /// Short-TTL open-mode project count, avoids a `COUNT(DISTINCT)` per miss.
    pub project_count_cache: ProjectCountCache,
    /// Per-IP ingest auth-failure limiter (never counts successful ingest).
    pub ingest_failure_limiter: SharedFailureLimiter,
    pub errored_sessions: Arc<ErroredSessions>,
    /// Peers trusted to set X-Forwarded-For / X-Real-IP (loopback plus
    /// `server.trusted_proxies`).
    pub trusted_proxies: Arc<crate::util::network::TrustedProxies>,
    pub encryptor: Option<Arc<SecretEncryptor>>,
    pub ingest_stats: Arc<IngestStats>,
    /// Admin browser sessions (per-login random handles; dropped on restart).
    pub admin_sessions: Arc<stackpit_auth::AdminSessionStore>,
    /// Browser OIDC client; empty until discovery lands, which may be after startup.
    pub oidc: OidcSlot,
    /// `Some` iff both `[auth.oauth]` and `[auth.mcp]` are configured.
    pub mcp: Option<Arc<McpRuntime>>,
    /// Short-TTL cache of per-project nav badge counts (display convenience).
    pub nav_cache: crate::queries::projects::NavCountsCache,
    /// Short-TTL cache of the assembled project list (avoids full-table `events` aggregations per render).
    pub project_list_cache: crate::queries::projects::ProjectListCache,
    /// Queues notifications to the dispatcher; used by the digest-test preview.
    pub notify_tx: tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>,
    /// Dispatch permits and client cache; shared so a queue replay doesn't double the outbound pressure.
    pub notify_runtime: crate::notify::NotifyRuntime,
    /// Commercial license status (lock-free `ArcSwap`); gates commercial
    /// features such as Prometheus metrics scraping.
    pub license: crate::commercial::LicenseHandle,
    pub metrics_handle: metrics_exporter_prometheus::PrometheusHandle,
    pub metrics_scrape_token: Option<secrecy::SecretString>,
    /// CSRF token for the no-auth loopback mode, random per process so a page
    /// in the operator's browser cannot forge a POST with a known constant.
    pub noauth_csrf_token: Arc<str>,
}

impl AppState {
    /// Nav badge counts for a project, served from a short-TTL cache to avoid re-aggregating the events table on every per-project page render.
    pub async fn nav_counts(&self, project_id: u64) -> crate::queries::ProjectNavCounts {
        crate::queries::projects::nav_counts_cached(&self.pool, &self.nav_cache, project_id).await
    }

    /// Delivery-queue context, so a UI replay takes the same path as the background drain.
    pub fn drain_ctx(&self) -> crate::notify::queue::DrainCtx {
        crate::notify::queue::DrainCtx {
            pool: self.pool.clone(),
            writer_pool: self.writer_pool.clone(),
            encryptor: self.encryptor.clone(),
            config: self.config.clone(),
            license: self.license.clone(),
            runtime: self.notify_runtime.clone(),
        }
    }

    /// Minimal state for exercising a handler against a real pool.
    #[cfg(test)]
    pub fn for_test(pool: DbPool) -> (Self, TestChannels) {
        use std::sync::atomic::AtomicUsize;

        let (writer_tx, writer_rx) = tokio::sync::mpsc::channel(64);
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(64);
        let ingest_stats = Arc::new(IngestStats::new());

        let state = AppState {
            config: Arc::new(Config::default()),
            writer: WriterHandle::new(
                vec![writer_tx],
                ingest_stats.clone(),
                Arc::new(AtomicUsize::new(0)),
                CancellationToken::new(),
            ),
            pool: pool.clone(),
            writer_pool: pool.clone(),
            auth_pool: pool.clone(),
            sourcemap_pool: pool.clone(),
            filter_engine: Arc::new(FilterEngine::new(
                Default::default(),
                0,
                Vec::new(),
                Vec::new(),
            )),
            discard_stats: Arc::new(DiscardStats::new()),
            auth_cache: Arc::new(dashmap::DashMap::new()),
            negative_auth_cache: Arc::new(dashmap::DashMap::new()),
            project_count_cache: Arc::new(parking_lot::Mutex::new(None)),
            ingest_failure_limiter: new_failure_limiter(),
            errored_sessions: Arc::new(new_errored_sessions()),
            trusted_proxies: Arc::new(
                crate::util::network::TrustedProxies::parse(&[]).expect("empty list parses"),
            ),
            encryptor: None,
            ingest_stats,
            admin_sessions: Arc::new(stackpit_auth::AdminSessionStore::new()),
            oidc: OidcSlot::default(),
            mcp: None,
            nav_cache: Arc::new(dashmap::DashMap::new()),
            project_list_cache: Arc::new(dashmap::DashMap::new()),
            notify_tx,
            notify_runtime: crate::notify::NotifyRuntime::new(),
            license: crate::commercial::fully_licensed(),
            metrics_handle: crate::metrics::install_metrics_recorder(),
            metrics_scrape_token: None,
            noauth_csrf_token: crate::util::crypto::random_hex::<32>().into(),
        };
        (
            state,
            TestChannels {
                writer_rx,
                notify_rx,
            },
        )
    }
}

/// `STACKPIT_METRICS_TOKEN`: unset or empty is `None`, shorter than [`MIN_SECRET_LEN`] is an error.
fn metrics_scrape_token(raw: Option<String>) -> Result<Option<secrecy::SecretString>> {
    let Some(token) = raw.filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if token.len() < MIN_SECRET_LEN {
        anyhow::bail!(
            "STACKPIT_METRICS_TOKEN is too short ({} chars); use at least {MIN_SECRET_LEN} characters",
            token.len()
        );
    }
    Ok(Some(secrecy::SecretString::from(token)))
}

/// Receivers for the channels `AppState::for_test` hands out; drop it and every send fails.
#[cfg(test)]
pub struct TestChannels {
    #[allow(dead_code)]
    pub writer_rx: tokio::sync::mpsc::Receiver<crate::writer::WriteMsg>,
    pub notify_rx: tokio::sync::mpsc::Receiver<crate::notify::NotificationEvent>,
}

// Static English-only landing page (no request context, no i18n chrome).
async fn ingest_landing() -> axum::response::Html<&'static str> {
    axum::response::Html(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Stackpit — Ingest</title>
<link rel="icon" type="image/png" href="/favicon.ico">
<style>
  * { margin: 0; padding: 0; box-sizing: border-box; }
  body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
         background: #0f1117; color: #c9d1d9; display: flex; align-items: center;
         justify-content: center; min-height: 100vh; }
  .card { max-width: 540px; padding: 2.5rem; text-align: center; }
  h1 { font-size: 1.8rem; color: #e6edf3; margin-bottom: 0.3rem; }
  .sub { color: #8b949e; font-size: 0.95rem; margin-bottom: 1.8rem; }
  .info { text-align: left; font-size: 0.85rem; line-height: 1.7; color: #8b949e; }
  .info strong { color: #c9d1d9; }
  hr { border: none; border-top: 1px solid #21262d; margin: 1.2rem 0; }
  .footer { font-size: 0.75rem; color: #484f58; margin-top: 1.5rem; }
  a { color: #58a6ff; text-decoration: none; }
  a:hover { text-decoration: underline; }
</style>
</head>
<body>
<div class="card">
  <h1>Stackpit</h1>
  <p class="sub">Sentry-compatible error tracking</p>
  <div class="info">
    <p><strong>This is the ingest port.</strong></p>
    <p>Sentry SDKs submit events here. Point your DSN at this address.</p>
    <hr>
    <p>The web UI and API are served on a separate port.</p>
    <p>Check <strong>/health</strong> for service status.</p>
  </div>
  <div class="footer">
    <p>Developed by <a href="https://gofranz.com/">Franz Geffke</a></p>
  </div>
</div>
</body>
</html>"#,
    )
}

/// Static liveness probe; metrics belong on an authed endpoint.
async fn health_handler() -> &'static str {
    "ok"
}

/// Public-ingest liveness probe; static body so it doesn't vary with traffic.
async fn ingest_health_handler() -> &'static str {
    "ok"
}

/// Router fallback for unmatched paths: styled HTML 404 for `/web` browse
/// routes, JSON `{"detail":...}` 404 for everything else (API, MCP, health) so
/// the API stays machine-readable.
async fn not_found_fallback(uri: axum::http::Uri) -> axum::response::Response {
    use axum::response::IntoResponse;
    if uri.path().starts_with("/web") {
        html::html_not_found()
    } else {
        api::ApiError::not_found("not found").into_response()
    }
}

/// Ceiling on producing an ingest response.
const INGEST_REQUEST_TIMEOUT_SECS: u64 = 30;

/// Ceiling on a chunk upload or an artifact-bundle assemble, which may wait for the one before it.
const UPLOAD_REQUEST_TIMEOUT_SECS: u64 = 300;

/// Ceiling on producing an admin response. Generous because deletes are awaited; one that takes longer still finishes.
const ADMIN_REQUEST_TIMEOUT_SECS: u64 = 300;

fn request_timeout(secs: u64) -> TimeoutLayer {
    TimeoutLayer::with_status_code(
        axum::http::StatusCode::REQUEST_TIMEOUT,
        std::time::Duration::from_secs(secs),
    )
}

/// The public listener's routes. Each group carries its own timeout; one on the merged router would cap uploads too.
fn ingest_router(state: AppState) -> Router {
    let server = &state.config.server;

    // Rate limiting: handled by filter engine at handler level.
    // CORS: permissive for SDKs. Body limit: 64MB for artifact bundles.
    let sentry_api = api::sentry_api_routes()
        .layer(request_timeout(INGEST_REQUEST_TIMEOUT_SECS))
        .merge(api::sentry_upload_routes().layer(request_timeout(UPLOAD_REQUEST_TIMEOUT_SECS)))
        .layer(axum::extract::DefaultBodyLimit::max(
            ARTIFACT_BUNDLE_BODY_LIMIT,
        ))
        .layer(RequestBodyLimitLayer::new(ARTIFACT_BUNDLE_BODY_LIMIT))
        .with_state(state.clone());

    // Tight limits for ingestion: compressed → decompress → decompressed.
    let ingest_routes = endpoints::routes(server.max_body_size, server.compressed_body_limit())
        .layer(request_timeout(INGEST_REQUEST_TIMEOUT_SECS))
        .with_state(state.clone());

    // Origin stays wildcard -- ingest is genuinely cross-origin from arbitrary
    // customer apps -- but methods and headers are narrowed to the SDK surface.
    use axum::http::header::{
        HeaderName, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, USER_AGENT,
    };
    use axum::http::Method;
    let ingest_cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::OPTIONS])
        .allow_headers([
            HeaderName::from_static("x-sentry-auth"),
            AUTHORIZATION,
            CONTENT_TYPE,
            CONTENT_ENCODING,
            USER_AGENT,
        ]);
    let cors_scoped = sentry_api.merge(ingest_routes).layer(ingest_cors);

    Router::new()
        .route("/", get(ingest_landing))
        .route("/favicon.ico", get(html::favicon))
        .route("/health", get(ingest_health_handler))
        .layer(request_timeout(INGEST_REQUEST_TIMEOUT_SECS))
        .with_state(state)
        .merge(cors_scoped)
        .layer(axum::middleware::from_fn(
            crate::metrics::track_http_metrics,
        ))
}

pub async fn run(config: Config, ingest_only: bool) -> Result<()> {
    let db_url = config.storage.database_url();

    let migration_pool = db::create_writer_pool(&db_url).await?;
    db::run_migrations(&migration_pool).await?;
    crate::oidc::grants::backfill_csrf_tokens(&migration_pool).await?;
    crate::queries::releases::backfill_version_sort(&migration_pool).await?;
    drop(migration_pool);

    let pool = db::create_pool(&db_url).await?;

    let config = Arc::new(config);

    let initial_data = match load_filter_data(&pool).await {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!("filter engine: initial load failed (fail-open): {e}");
            crate::filter::FilterData::default()
        }
    };

    // FilterEngine must exist before writer::spawn so the writer can reference it.
    let filter_engine = Arc::new(FilterEngine::new(
        initial_data,
        config.filter.rate_limit,
        config.filter.excluded_environments.clone(),
        config.filter.blocked_user_agents.clone(),
    ));

    let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1000);
    let digest_notify_tx = notify_tx.clone();
    let web_notify_tx = notify_tx.clone();

    // Writer-side pools. SQLite: one single-connection pool per subsystem so a
    // slow background task can't head-of-line-block the writer on the lone write
    // connection. Postgres: one shared foreground pool of four connections plus
    // a small background pool.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    let (writer_pool, bg_writer_pool, auth_pool, sourcemap_pool, mcp_writer_pool) = (
        db::create_writer_pool(&db_url).await?,
        db::create_writer_pool(&db_url).await?,
        db::create_writer_pool(&db_url).await?,
        db::create_writer_pool(&db_url).await?,
        db::create_writer_pool(&db_url).await?,
    );

    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    let (writer_pool, bg_writer_pool, auth_pool, sourcemap_pool, mcp_writer_pool) = {
        let writer = db::create_writer_pool(&db_url).await?;
        let bg = db::create_bg_pool(&db_url).await?;
        (writer.clone(), bg, writer.clone(), writer.clone(), writer)
    };

    let ingest_stats = Arc::new(IngestStats::new());

    // Admin direct-writes reuse the actor's pool (on SQLite, its single write connection).
    let admin_writer_pool = writer_pool.clone();

    // SQLite is single-writer by nature: one ingest task on the shared write pool.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    let (ingest_pool, ingest_writers) = {
        if config.storage.ingest_writers > 1 {
            tracing::warn!("storage.ingest_writers > 1 has no effect on SQLite; using 1");
        }
        (writer_pool, 1usize)
    };
    // Postgres: dedicated pool sized to the configured concurrent writer count,
    // plus one connection for the aggregation task.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    let (ingest_pool, ingest_writers) = {
        let n = config.storage.ingest_writers.clamp(1, 16);
        (db::create_ingest_pool(&db_url, n + 1).await?, n as usize)
    };

    // Clamp to the total queue capacity; a larger cap would never fill anyway.
    let ingest_batch_size = config.storage.ingest_batch_size.clamp(1, 50_000) as usize;

    let (writer_tx, writer_join) = writer::spawn(
        ingest_pool,
        Some(notify_tx),
        Arc::clone(&ingest_stats),
        ingest_writers,
        ingest_batch_size,
    )
    .await?;

    let discard_stats = Arc::new(DiscardStats::new());

    let bg_cancel = CancellationToken::new();
    crate::background::spawn_retention_task(
        bg_writer_pool.clone(),
        config.storage.resolved_retention(),
        bg_cancel.child_token(),
    );
    crate::background::spawn_discard_stats_task(
        bg_writer_pool.clone(),
        Arc::clone(&discard_stats),
        bg_cancel.child_token(),
    );
    crate::background::spawn_wal_checkpoint_task(bg_writer_pool.clone(), bg_cancel.child_token());
    crate::background::spawn_analyze_task(bg_writer_pool.clone(), bg_cancel.child_token());
    if !ingest_only {
        crate::background::spawn_digest_task(
            bg_writer_pool.clone(),
            digest_notify_tx,
            bg_cancel.child_token(),
        );
    }
    // OIDC grants / revocation markers / JTI dedupe -- hourly purge.
    crate::background::spawn_oidc_cleanup_task(
        bg_writer_pool.clone(),
        config.auth.oauth.refresh_token_max_ttl_secs as i64,
        bg_cancel.child_token(),
    );

    let auth_cache: AuthCache = Arc::new(dashmap::DashMap::new());
    let negative_auth_cache: NegativeAuthCache = Arc::new(dashmap::DashMap::new());
    let project_count_cache: ProjectCountCache = Arc::new(parking_lot::Mutex::new(None));
    let ingest_failure_limiter = new_failure_limiter();

    // Config::validate already rejected malformed entries; this re-parse is the
    // single runtime source of truth for header trust.
    let trusted_proxies = Arc::new(
        crate::util::network::TrustedProxies::parse(&config.server.trusted_proxies)
            .map_err(anyhow::Error::msg)?,
    );

    let encryptor = SecretEncryptor::from_config_or_env(config.server.master_key.as_ref())
        .map_err(anyhow::Error::msg)?
        .map(Arc::new);

    if encryptor.is_none() {
        let count = crate::queries::integrations::count_encrypted(&pool).await?;

        if count > 0 {
            anyhow::bail!(
                "STACKPIT_MASTER_KEY is not set but {count} integration(s) have encrypted secrets. \
                 Set STACKPIT_MASTER_KEY to the same key used when the secrets were created, \
                 otherwise those secrets cannot be decrypted and notifications will fail."
            );
        }

        tracing::warn!(
            "STACKPIT_MASTER_KEY is not set: integration secrets cannot be stored. \
             Creating an integration that needs a secret will be rejected. \
             Set a 64-character hex key to enable secret storage."
        );
    }

    let oauth_configured = config.auth.oauth.is_enabled();

    // OAuth stores IdP tokens server-side; refuse without the master key.
    if oauth_configured && encryptor.is_none() {
        anyhow::bail!(
            "OAuth/OIDC is enabled but STACKPIT_MASTER_KEY is not set. \
             Server-side tokens must be encrypted at rest; \
             set STACKPIT_MASTER_KEY (64 hex chars) and restart."
        );
    }

    // Built from config, not from a successful discovery, so a later retry still has one.
    let revocation_store = oauth_configured
        .then(|| crate::oidc::revocations::DbRevocationStore::new(auth_pool.clone()));

    // Discovery failure retries in the background unless `required=true`.
    let boot_client = if oauth_configured {
        match OidcClient::discover(&config.auth.oauth, config.auth.mcp.jwks_cache_ttl_secs).await {
            Ok(c) => {
                tracing::info!("OIDC client ready (issuer discovery succeeded)");
                c.spawn_refresh(bg_cancel.child_token());
                Some(Arc::new(c))
            }
            Err(e) if config.auth.oauth.required => {
                anyhow::bail!("OIDC discovery failed and auth.oauth.required=true: {e:#}");
            }
            Err(e) => {
                tracing::error!(
                    "OIDC discovery failed at startup: {e:#}. Browser sign-in and /mcp \
                     are down (admin-token only) and will come up on their own once the \
                     issuer answers."
                );
                None
            }
        }
    } else {
        None
    };

    let oidc = match boot_client {
        Some(client) => OidcSlot::ready(OidcReady { client }),
        None => {
            let slot = OidcSlot::default();
            if oauth_configured {
                crate::oidc::discovery::spawn_retry(
                    slot.clone(),
                    bg_cancel.child_token(),
                    config.clone(),
                );
            }
            slot
        }
    };

    let mcp = build_mcp_runtime(
        &config,
        oidc.clone(),
        mcp_writer_pool,
        revocation_store.clone(),
    )?;

    let grace_days = crate::commercial::GRACE_DAYS;
    let license = crate::commercial::LicenseHandle::new(
        crate::commercial::LicenseStatus::Unlicensed,
        grace_days,
    );
    license.swap(crate::commercial::store::load(&pool, license.verifier(), grace_days).await);
    crate::commercial::spawn_reclassify(license.clone(), bg_cancel.child_token());

    let notify_runtime = crate::notify::NotifyRuntime::new();
    {
        let notify_pool = pool.clone();
        let notify_encryptor = encryptor.clone();
        let notify_config = config.clone();
        let notify_rate_limiter = Arc::new(crate::notify::rate_limit::NotifyRateLimiter::new(
            config.notifications.rate_limit_per_project,
            config.notifications.rate_limit_global,
        ));
        crate::notify::spawn_dispatcher(
            notify_rx,
            notify_pool,
            bg_writer_pool.clone(),
            notify_encryptor,
            notify_config,
            notify_rate_limiter,
            license.clone(),
            notify_runtime.clone(),
        );
    }

    if !ingest_only {
        crate::notify::queue::spawn_notify_queue_drain(
            crate::notify::queue::DrainCtx {
                pool: pool.clone(),
                writer_pool: bg_writer_pool.clone(),
                encryptor: encryptor.clone(),
                config: config.clone(),
                license: license.clone(),
                runtime: notify_runtime.clone(),
            },
            bg_cancel.child_token(),
        );
    }

    let metrics_handle = crate::metrics::install_metrics_recorder();
    crate::background::spawn_metrics_upkeep(metrics_handle.clone(), bg_cancel.child_token());
    let metrics_scrape_token = metrics_scrape_token(std::env::var("STACKPIT_METRICS_TOKEN").ok())?;

    let state = AppState {
        config: config.clone(),
        writer: writer_tx.clone(),
        pool: pool.clone(),
        writer_pool: admin_writer_pool,
        auth_pool: auth_pool.clone(),
        sourcemap_pool,
        filter_engine,
        discard_stats,
        auth_cache,
        negative_auth_cache,
        project_count_cache,
        ingest_failure_limiter,
        errored_sessions: Arc::new(new_errored_sessions()),
        trusted_proxies,
        encryptor,
        ingest_stats,
        admin_sessions: Arc::new(stackpit_auth::AdminSessionStore::new()),
        oidc: oidc.clone(),
        mcp: mcp.clone(),
        nav_cache: Arc::new(dashmap::DashMap::new()),
        project_list_cache: Arc::new(dashmap::DashMap::new()),
        notify_tx: web_notify_tx,
        notify_runtime,
        license,
        metrics_handle,
        metrics_scrape_token,
        noauth_csrf_token: crate::util::crypto::random_hex::<32>().into(),
    };

    let ingest_router = ingest_router(state.clone());

    // Outermost: rewrites the path before routing so Sentry's trailing-slash
    // requests match the canonical (slash-less) routes. Must wrap the whole
    // service; a `Router::layer` would run after routing, too late to help.
    let ingest_app = ServiceExt::<Request>::into_make_service_with_connect_info::<
        std::net::SocketAddr,
    >(NormalizePath::trim_trailing_slash(ingest_router));

    let ingest_bind = &config.server.ingest_bind;
    let ingest_listener = tokio::net::TcpListener::bind(ingest_bind)
        .await
        .with_context(|| format!("cannot listen on {ingest_bind}"))?;

    if ingest_only {
        tracing::info!("ingestion listening on {ingest_bind} (ingest-only mode)");

        crate::background::spawn_filter_reload(
            state.pool,
            state.filter_engine,
            std::time::Duration::from_secs(60),
            bg_cancel.child_token(),
        );

        serve_with_shutdown(writer_tx, writer_join, bg_cancel, |tx| {
            let mut ingest_rx = tx.subscribe();
            let ingest_server =
                axum::serve(ingest_listener, ingest_app).with_graceful_shutdown(async move {
                    let _ = ingest_rx.wait_for(|&v| v).await;
                });
            vec![(
                "ingest",
                Box::pin(async move { ingest_server.await }) as ServerFuture,
            )]
        })
        .await;
    } else {
        let rate_limiter = middleware::new_rate_limiter_state(state.trusted_proxies.clone());

        // MCP is merged further down, outside this layer, so its streaming
        // responses are not cut off.
        let web_and_api = Router::new()
            .merge(api::routes())
            .merge(html::routes())
            .layer(request_timeout(ADMIN_REQUEST_TIMEOUT_SECS));

        let admin_app = Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(crate::metrics::metrics_handler))
            .merge(web_and_api)
            .layer(RequestBodyLimitLayer::new(config.server.max_body_size))
            .layer(RequestDecompressionLayer::new())
            .layer(RequestBodyLimitLayer::new(
                config.server.compressed_body_limit(),
            ))
            .layer(axum::middleware::from_fn_with_state(
                middleware::CsrfConfig {
                    max_body_size: config.server.max_body_size,
                },
                middleware::csrf_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                middleware::web_auth_middleware,
            ));

        // MCP router: bearer auth, no cookies. Merged when MCP and OAuth are configured.
        let mcp_app = mcp.as_ref().map(crate::mcp::routes).unwrap_or_default();

        let admin_app = admin_app
            .merge(mcp_app)
            .fallback(not_found_fallback)
            .layer(axum::middleware::from_fn(
                crate::metrics::track_http_metrics,
            ))
            .layer(axum::middleware::from_fn_with_state(
                rate_limiter,
                middleware::rate_limit_middleware,
            ))
            .layer(axum::middleware::from_fn(
                middleware::security_headers_middleware,
            ))
            .with_state(state);

        let admin_bind = &config.server.bind;
        let admin_listener = tokio::net::TcpListener::bind(admin_bind)
            .await
            .with_context(|| format!("cannot listen on {admin_bind}"))?;

        tracing::info!("ingestion listening on {ingest_bind}");
        tracing::info!("admin listening on {admin_bind}");
        if mcp.is_some() {
            tracing::info!("mcp endpoint enabled at /mcp");
        }

        serve_with_shutdown(writer_tx, writer_join, bg_cancel, |tx| {
            let mut ingest_rx = tx.subscribe();
            let mut admin_rx = tx.subscribe();
            let ingest_server =
                axum::serve(ingest_listener, ingest_app).with_graceful_shutdown(async move {
                    let _ = ingest_rx.wait_for(|&v| v).await;
                });
            // ConnectInfo must be inserted here or the rate limiter loses its
            // per-IP keys and collapses to one shared bucket.
            let admin_server = axum::serve(
                admin_listener,
                admin_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = admin_rx.wait_for(|&v| v).await;
            });
            vec![
                (
                    "ingest",
                    Box::pin(async move { ingest_server.await }) as ServerFuture,
                ),
                (
                    "admin",
                    Box::pin(async move { admin_server.await }) as ServerFuture,
                ),
            ]
        })
        .await;
    }

    Ok(())
}

type ServerFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>;

/// Runs one or two `axum::serve` futures behind a single shared watch-channel
/// shutdown signal, with a 5s force-exit ceiling once draining begins.
///
/// `build_servers` receives the sender so each server can subscribe its own
/// graceful-shutdown receiver before the signal task is spawned.
///
/// Shutdown order matters: the HTTP listeners finish their graceful drain
/// first, and only then is the writer cancelled and drained, so every event
/// acknowledged with a 200 is still flushed instead of being discarded behind
/// the writer's shutdown sentinel.
async fn serve_with_shutdown<F>(
    writer_tx: WriterHandle,
    writer_join: tokio::task::JoinHandle<()>,
    bg_cancel: CancellationToken,
    build_servers: F,
) where
    F: FnOnce(&tokio::sync::watch::Sender<bool>) -> Vec<(&'static str, ServerFuture)>,
{
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let servers = build_servers(&shutdown_tx);
    let mut timeout_rx = shutdown_tx.subscribe();

    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutdown signal received, draining HTTP connections...");
        let _ = signal_tx.send(true);
    });

    let mut server_set = tokio::task::JoinSet::new();
    for (label, server) in servers {
        server_set.spawn(async move {
            if let Err(e) = server.await {
                tracing::error!("{label} server error: {e}");
            }
        });
    }

    // Wait for every listener to drain; the first to finish (graceful or a
    // spontaneous error) signals the rest so the 5s ceiling always arms.
    let drain_servers = async {
        while server_set.join_next().await.is_some() {
            let _ = shutdown_tx.send(true);
        }
    };
    tokio::select! {
        _ = drain_servers => {}
        _ = async {
            let _ = timeout_rx.wait_for(|&v| v).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            tracing::warn!("graceful shutdown timed out after 5s, forcing exit");
        } => {}
    }

    // Listeners are gone (or the force ceiling hit): no new acks can be issued,
    // so it is now safe to stop background tasks and drain the writer.
    tracing::info!("HTTP listeners stopped, draining writer...");
    bg_cancel.cancel();
    let _ = writer_tx.shutdown();
    match tokio::time::timeout(std::time::Duration::from_secs(4), writer_join).await {
        Ok(Ok(())) => tracing::info!("writer drained successfully"),
        Ok(Err(e)) => tracing::error!("writer task panicked: {e}"),
        Err(_) => tracing::warn!("writer drain timed out after 4s"),
    }
}

/// Requires `[auth.oauth]` and `[auth.mcp].audience`. Config errors fail startup;
/// the gate itself waits for discovery to fill `oidc`.
/// `Ok(None)` = MCP not configured.
fn build_mcp_runtime(
    config: &Config,
    oidc: OidcSlot,
    writer_pool: DbPool,
    revocation_store: Option<crate::oidc::revocations::DbRevocationStore>,
) -> Result<Option<Arc<McpRuntime>>> {
    if !config.auth.mcp.is_enabled() || !config.auth.oauth.is_enabled() {
        return Ok(None);
    }

    let mcp = &config.auth.mcp;
    let oauth = &config.auth.oauth;

    let audience = mcp
        .audience
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("auth.mcp.audience is required"))?
        .to_string();
    let issuer = oauth
        .issuer_url
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!("auth.oauth.issuer_url is required when auth.mcp is enabled")
        })?
        .to_string();
    let jwks_url = mcp
        .jwks_url
        .as_deref()
        .map(|url| {
            url::Url::parse(url)
                .map_err(|e| anyhow::anyhow!("auth.mcp.jwks_url '{url}' is not a URL: {e}"))
        })
        .transpose()?;

    // Well-known absolute URL: prefer external_url (proxy-aware).
    let resource_base = config
        .server
        .external_url
        .as_deref()
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| audience.trim_end_matches('/').to_string());
    let resource_metadata_url = format!("{resource_base}{}", crate::mcp::WELL_KNOWN_PATH);
    // RFC 9728 3.3: the document's `resource` must match the identifier implied
    // by the URL it is served from, and that URL is fixed at `/mcp` here.
    if !audience.trim_end_matches('/').ends_with("/mcp") {
        tracing::warn!(
            audience = %audience,
            "auth.mcp.audience does not end in /mcp; conformant clients will discard the \
             protected-resource metadata served at /.well-known/oauth-protected-resource/mcp"
        );
    }

    let origins = crate::mcp::OriginPolicy::new(
        config.server.external_url.as_deref(),
        &audience,
        &mcp.allowed_origins,
    );
    let spec = GateSpec {
        audience,
        issuer,
        resource_metadata_url,
        introspection_url: mcp.introspection_url.clone(),
        introspection_client_id: mcp.introspection_client_id.clone(),
        introspection_client_secret: mcp.introspection_client_secret.clone(),
        jwks_url,
        jwks_cache_ttl_secs: mcp.jwks_cache_ttl_secs,
        cache_ttl_secs: mcp.effective_cache_ttl_secs(),
        cache_max_ttl_secs: mcp.cache_max_ttl_secs,
        // Same `users` table for MCP + browser-OIDC.
        provisioner: Some(Arc::new(crate::mcp::DbProvisioner::new(writer_pool))),
        revocation: revocation_store.map(|r| r.into_arc()),
    };

    Ok(Some(Arc::new(McpRuntime::new(spec, origins, oidc)?)))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                tracing::error!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::{metrics_scrape_token, not_found_fallback};
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use tower::ServiceExt;

    async fn fallback_response(uri: &str) -> axum::response::Response {
        let app = Router::<()>::new().fallback(not_found_fallback);
        app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn only_source_map_uploads_get_the_long_timeout() {
        use tower_http::normalize_path::NormalizePath;

        // Every handler blocks on its first query while the only connection is held.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(3600))
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let _conn = pool.acquire().await.unwrap();
        let (state, _channels) = super::AppState::for_test(pool);
        let app = NormalizePath::trim_trailing_slash(super::ingest_router(state));
        tokio::time::pause();

        let sentry = "/api/0/organizations/o";
        let project = "/api/0/projects/o/1";
        let release = r#"{"version":"v1","projects":[1]}"#;
        let key = "sentry_key=0123456789abcdef0123456789abcdef";
        let cases = [
            ("GET", format!("{sentry}/chunk-upload"), "", 300),
            ("POST", format!("{sentry}/chunk-upload"), "", 300),
            (
                "POST",
                format!("{sentry}/artifactbundle/assemble"),
                r#"{"chunks":[]}"#,
                300,
            ),
            ("GET", project.to_string(), "", 30),
            ("POST", format!("{sentry}/releases"), release, 30),
            ("POST", format!("{project}/releases"), release, 30),
            ("PUT", format!("{sentry}/releases/v1"), "{}", 30),
            ("PUT", format!("{project}/releases/v1"), "{}", 30),
            ("POST", "/api/1/envelope".into(), "", 30),
            ("POST", "/api/1/store".into(), "", 30),
            ("POST", "/api/1/security".into(), "", 30),
            ("POST", "/api/1/minidump".into(), "", 30),
        ];
        for (method, path, body, secs) in cases {
            let content_type = match body {
                "" => "multipart/form-data; boundary=x",
                _ => "application/json",
            };
            for slash in ["", "/"] {
                let uri = format!("{path}{slash}?{key}");
                let mut request = Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer spk_test")
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap();
                let addr: std::net::SocketAddr = "127.0.0.1:40000".parse().unwrap();
                request
                    .extensions_mut()
                    .insert(axum::extract::ConnectInfo(addr));

                let started = tokio::time::Instant::now();
                let status = app.clone().oneshot(request).await.unwrap().status();
                assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{method} {uri}");
                assert_eq!(started.elapsed().as_secs(), secs, "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn unmatched_web_path_renders_styled_html_404() {
        let resp = fallback_response("/web/does-not-exist").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let ct = resp.headers().get(header::CONTENT_TYPE).unwrap();
        assert!(ct.to_str().unwrap().starts_with("text/html"));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(
            html.contains("/web/_assets/style.css"),
            "expected styled shell, got: {html}"
        );
    }

    #[tokio::test]
    async fn favicon_is_served_at_the_root() {
        let app =
            Router::<()>::new().route("/favicon.ico", axum::routing::get(crate::html::favicon));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/favicon.ico")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
    }

    #[tokio::test]
    async fn unmatched_api_path_returns_json_404() {
        let resp = fallback_response("/api/0/nope").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let ct = resp.headers().get(header::CONTENT_TYPE).unwrap();
        assert!(ct.to_str().unwrap().starts_with("application/json"));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("\"detail\""));
    }

    #[test]
    fn metrics_scrape_token_enforces_min_length() {
        use secrecy::ExposeSecret;

        assert!(metrics_scrape_token(None).unwrap().is_none());
        assert!(metrics_scrape_token(Some(String::new())).unwrap().is_none());
        assert!(metrics_scrape_token(Some("a".repeat(15))).is_err());
        let token = metrics_scrape_token(Some("a".repeat(16))).unwrap().unwrap();
        assert_eq!(token.expose_secret(), "a".repeat(16));
    }
}
