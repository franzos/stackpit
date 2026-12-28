//! Browser auth gate: resolves the request identity into [`AuthContext`].
//!
//! Priority:
//! 1. **admin_token** (header or cookie) -- break-glass, never hits the IdP.
//! 2. **`sp_grant` cookie** -- look up the server-side grant (the browser
//!    session), refresh the IdP tokens if they're close to expiring, inject
//!    `AuthContext`. The grant row is the session: refresh `invalid_grant`,
//!    back-channel logout, logout, the absolute and idle TTLs, and an expired
//!    access token with no refresh token delete it.
//! 3. Otherwise -- redirect to `/web/login` (or 401 JSON for API clients).
//!
//! Public paths (assets, OAuth callback) skip the gate entirely.

use axum::body::Body;
use axum::http::{HeaderValue, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use secrecy::ExposeSecret;
use stackpit_auth::axum_ext::middleware as auth_mw;
use stackpit_auth::{AuthContext, PrincipalId};

use crate::middleware::{derive_admin_csrf_token, CsrfToken};
use crate::oidc::cookies::{append_set_cookie, clear_grant_cookie};
use crate::oidc::grants::{self, GrantHandle};
use crate::oidc::refresh::{self, RefreshOutcome};
use crate::server::AppState;

/// Refresh-ahead margin. Eager refresh costs one extra `/token` call.
const REFRESH_MARGIN_SECS: i64 = 60;

/// `last_used_at` is written at most this often per grant.
const TOUCH_MIN_INTERVAL_SECS: i64 = 60;

/// Public paths (includes OAuth callback + IdP pushes + ops health).
fn is_public_path(path: &str) -> bool {
    path == "/web/login"
        || path == "/health"
        || path == "/metrics"
        || path == "/favicon.ico"
        || path.starts_with("/web/_assets/")
        || path.starts_with("/web/lang/")
        || path == "/web/auth/login"
        || path == "/web/auth/callback"
        || path == "/web/auth/backchannel-logout"
        || path == "/web/auth/account-deletion"
}

/// URI authority if present (HTTP/2, absolute-form), else every `Host` value; unparseable ones become `""`.
fn request_hosts(req: &Request<Body>) -> Vec<String> {
    if let Some(authority) = req.uri().authority() {
        return vec![authority.host().to_owned()];
    }
    req.headers()
        .get_all(axum::http::header::HOST)
        .iter()
        .map(|v| {
            v.to_str()
                .ok()
                .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
                .map(|a| a.host().to_owned())
                .unwrap_or_default()
        })
        .collect()
}

/// `host` is port-less, with IPv6 in brackets.
fn host_allowed(host: &str, bind: &str, external_url: Option<&str>) -> bool {
    if ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|h| host.eq_ignore_ascii_case(h))
    {
        return true;
    }
    let bind_host = bind.parse::<std::net::SocketAddr>().ok().map(|a| match a {
        std::net::SocketAddr::V4(v4) => v4.ip().to_string(),
        std::net::SocketAddr::V6(v6) => format!("[{}]", v6.ip()),
    });
    if bind_host.is_some_and(|b| host.eq_ignore_ascii_case(&b)) {
        return true;
    }
    external_url
        .and_then(|u| url::Url::parse(u).ok())
        .is_some_and(|u| u.host_str().is_some_and(|h| host.eq_ignore_ascii_case(h)))
}

pub async fn web_auth_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();

    let admin_token = state.config.server.admin_token.as_ref();
    // Configured, not discovered - a pending discovery must not open the no-auth pass-through.
    let oauth_configured = state.config.auth.oauth.is_enabled();
    let oidc_ready = state.oidc.get();
    let secure_cookies = state.config.server.cookies_should_be_secure();

    // Defense-in-depth: pass-through only when the ack flag is true;
    // config validation already enforces loopback + ack at startup.
    if admin_token.is_none() && !oauth_configured {
        // DNS-rebinding defence: a foreign name resolving to loopback must not get superuser.
        let server = &state.config.server;
        let hosts = request_hosts(&req);
        if hosts.is_empty()
            || !hosts
                .iter()
                .all(|h| host_allowed(h, &server.bind, server.external_url.as_deref()))
        {
            return (axum::http::StatusCode::FORBIDDEN, "forbidden host").into_response();
        }
        if state.config.server.no_auth_loopback_acknowledged {
            // Pass-through auth still needs a CSRF token a foreign page cannot
            // guess; the per-process value is minted at boot.
            req.extensions_mut()
                .insert(CsrfToken(state.noauth_csrf_token.to_string()));
            req.extensions_mut()
                .insert(crate::orgs::extractor::ActiveOrg::bare(1, None));
            return next.run(req).await;
        }
        return unauthenticated_response(&req, secure_cookies);
    }

    if is_public_path(&path) {
        return next.run(req).await;
    }

    // 1. admin_token break-glass -- works even when Hydra is down.
    if let Some(expected) = admin_token {
        let admin_cookie = crate::html::login::admin_cookie_name(secure_cookies);
        if let Some(ctx) = auth_mw::resolve_admin(
            req.headers(),
            expected.expose_secret(),
            admin_cookie,
            &state.admin_sessions,
        ) {
            // Same salt cookie feeds render (here) and verify (csrf_middleware
            // reads the CsrfToken we insert), so the tokens always match. A
            // logged-in admin missing the cookie gets a fresh salt set below.
            let salt_cookie = crate::html::login::csrf_salt_cookie_name(secure_cookies);
            let (salt, set_salt) =
                match crate::middleware::cookie::read_cookie(req.headers(), salt_cookie) {
                    Some(s) => (s.to_string(), false),
                    None => (crate::util::crypto::random_hex::<32>(), true),
                };
            let csrf = derive_admin_csrf_token(expected.expose_secret(), &salt);
            req.extensions_mut().insert(ctx);
            req.extensions_mut().insert(CsrfToken(csrf));
            let admin_org_id = state
                .encryptor
                .as_deref()
                .and_then(|enc| {
                    crate::middleware::cookie::read_cookie(
                        req.headers(),
                        crate::orgs::extractor::ACTIVE_ORG_COOKIE,
                    )
                    .and_then(|v| crate::orgs::extractor::unpack(enc, v))
                })
                .unwrap_or(1);
            req.extensions_mut()
                .insert(crate::orgs::extractor::ActiveOrg::bare(admin_org_id, None));
            let mut resp = next.run(req).await;
            if set_salt {
                if let Ok(val) =
                    crate::html::login::build_csrf_salt_cookie(&salt, secure_cookies).parse()
                {
                    resp.headers_mut().append("set-cookie", val);
                }
            }
            return resp;
        }
    }

    // 2. sp_grant cookie -- BFF token vault lookup.
    if oauth_configured {
        // No slot yet = discovery still pending, not a misconfiguration.
        let (Some(ready), Some(encryptor)) = (oidc_ready.as_ref(), state.encryptor.as_ref()) else {
            return unauthenticated_response(&req, secure_cookies);
        };
        let oidc = &ready.client;

        // Pure SELECT (grants::load), so it belongs on the read pool rather than
        // the single-connection writer every request would otherwise serialize on.
        let Some(grant) =
            grants::resolve_from_headers(req.headers(), secure_cookies, encryptor, &state.pool)
                .await
        else {
            return unauthenticated_response(&req, secure_cookies);
        };
        let handle = grant.handle.clone();

        // Logout must succeed even with an expired or revoked access token, so it
        // skips the eager refresh. Inject the per-grant CSRF token so
        // the synchronizer check passes; the handler does the actual teardown.
        if path == "/web/logout" {
            req.extensions_mut()
                .insert(CsrfToken(grant.csrf_token.clone()));
            return next.run(req).await;
        }

        let now = chrono::Utc::now().timestamp();
        let cap = state.config.auth.oauth.session_max_ttl_secs;
        if session_expired(grant.created_at, now, cap) {
            tracing::info!("session absolute TTL exceeded; forcing re-login");
            grants::forget(&state.auth_pool, &handle).await;
            return unauthenticated_response(&req, secure_cookies);
        }
        if grant.idle_expired(now, state.config.auth.oauth.session_idle_ttl_secs) {
            tracing::info!("session idle TTL exceeded; forcing re-login");
            grants::forget(&state.auth_pool, &handle).await;
            return unauthenticated_response(&req, secure_cookies);
        }
        if grant.refresh_token.is_none() && grant.access_exp <= now {
            tracing::info!("access token expired with no refresh token; forcing re-login");
            grants::forget(&state.auth_pool, &handle).await;
            return unauthenticated_response(&req, secure_cookies);
        }
        // Checked here too so a recent grant doesn't take the SQLite write lock.
        if now.saturating_sub(grant.last_used_at) >= TOUCH_MIN_INTERVAL_SECS {
            if let Err(e) =
                grants::touch(&state.auth_pool, &handle, now, TOUCH_MIN_INTERVAL_SECS).await
            {
                tracing::warn!("grant touch failed: {e:#}");
            }
        }
        let grant = if grant.should_refresh(now, REFRESH_MARGIN_SECS) {
            match refresh::refresh(&state.auth_pool, encryptor, oidc, &grant).await {
                Ok(RefreshOutcome::Refreshed(g)) => g,
                Ok(RefreshOutcome::InvalidGrant) => {
                    tracing::info!("refresh token rejected; forcing re-login");
                    grants::forget(&state.auth_pool, &handle).await;
                    return unauthenticated_response(&req, secure_cookies);
                }
                Ok(RefreshOutcome::Transient(msg)) => {
                    tracing::warn!("transient refresh failure ({msg}); keeping the session");
                    grant
                }
                Err(e) => {
                    tracing::error!("refresh DB write failed: {e:#}");
                    grant
                }
            }
        } else {
            grant
        };

        // Stable grant handle so audit logs correlate per browser session.
        let handle_uuid = handle_to_uuid(&grant.handle);
        // GrantRecord's `Drop` zeroizes tokens -- clone iss/sub instead of moving.
        let ctx = AuthContext::User {
            iss: grant.iss.clone(),
            sub: grant.sub.clone(),
            principal_id: PrincipalId::Session(handle_uuid),
        };
        if let AuthContext::User { iss, sub, .. } = &ctx {
            tracing::debug!(
                target: "stackpit::auth",
                auth_source = %ctx.source(),
                iss = %iss,
                sub = %sub,
                principal_id = %handle_uuid,
                "request authenticated",
            );
        }
        let csrf = grant.csrf_token.clone();
        let user_id = grant.user_id;
        req.extensions_mut().insert(ctx);
        req.extensions_mut().insert(CsrfToken(csrf));
        // Locale ladder step 3 (persisted preference) is only reachable when
        // neither a valid `?lang=` query nor a valid `sp_locale` cookie wins;
        // skip the SELECT otherwise. Mirrors resolve_locale's query/cookie logic.
        let query_or_cookie_wins = req
            .uri()
            .query()
            .and_then(|q| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix("lang="))
                    .and_then(crate::locale::accept)
            })
            .or_else(|| crate::locale::read_locale_cookie(req.headers()))
            .is_some();
        let preferred = if query_or_cookie_wins {
            None
        } else {
            crate::queries::users::get_preferred_language(&state.pool, user_id)
                .await
                .unwrap_or(None)
        };
        req.extensions_mut()
            .insert(crate::html::utils::PreferredLanguage(preferred));
        // Fail closed: a DB error here must not fabricate a membership.
        let active_org = match resolve_session_active_org(
            &state.pool,
            &state.auth_pool,
            user_id,
            req.headers(),
            state.encryptor.as_deref(),
        )
        .await
        {
            Ok(org) => org,
            Err(e) => {
                tracing::error!("active-org resolution failed for user {user_id}: {e:#}");
                return internal_error_response(&req);
            }
        };
        req.extensions_mut().insert(active_org);
        return next.run(req).await;
    }

    // 3. No identity.
    unauthenticated_response(&req, secure_cookies)
}

/// Load memberships and resolve which org is active for a browser session
/// user. DB errors propagate so the caller can fail closed instead of
/// fabricating a membership.
async fn resolve_session_active_org(
    read_pool: &crate::db::DbPool,
    write_pool: &crate::db::DbPool,
    user_id: i64,
    headers: &axum::http::HeaderMap,
    encryptor: Option<&crate::util::crypto::SecretEncryptor>,
) -> anyhow::Result<crate::orgs::extractor::ActiveOrg> {
    use crate::orgs::extractor::{resolve_active_org, unpack, ActiveOrg, ACTIVE_ORG_COOKIE};
    use crate::queries::orgs::{ensure_personal_org, list_memberships, personal_org_id};

    // Read-only on the hot path; login (OIDC reconcile) already ensured the
    // personal org. The upsert fallback only fires for sessions that predate
    // that guarantee (e.g. grants surviving an upgrade), and needs the writer.
    let personal_org_id = match personal_org_id(read_pool, user_id).await? {
        Some(id) => id,
        None => ensure_personal_org(write_pool, user_id).await?,
    };

    let memberships = list_memberships(read_pool, user_id).await?;

    let cookie_org = encryptor.and_then(|enc| {
        crate::middleware::cookie::read_cookie(headers, ACTIVE_ORG_COOKIE)
            .and_then(|v| unpack(enc, v))
    });

    let member_ids: Vec<i64> = memberships.iter().map(|m| m.org_id).collect();
    let org_id = resolve_active_org(cookie_org, &member_ids, personal_org_id);

    let active = memberships.iter().find(|m| m.org_id == org_id);
    let role = active
        .map(|m| crate::orgs::Role::parse(&m.role))
        .unwrap_or(crate::orgs::Role::Member);
    let org_name = active.map(|m| m.name.clone().unwrap_or_else(|| m.slug.clone()));

    Ok(ActiveOrg {
        session_org_id: org_id,
        role: Some(role),
        org_name,
        memberships: memberships
            .iter()
            .map(|m| (m.org_id, crate::orgs::Role::parse(&m.role)))
            .collect(),
    })
}

fn internal_error_response(req: &Request<Body>) -> Response {
    let status = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    if auth_mw::wants_html(req.headers()) {
        (status, "internal error").into_response()
    } else {
        (
            status,
            axum::Json(serde_json::json!({ "error": "internal error" })),
        )
            .into_response()
    }
}

fn unauthenticated_response(req: &Request<Body>, secure_cookies: bool) -> Response {
    let mut resp = if auth_mw::wants_html(req.headers()) {
        Redirect::to("/web/login").into_response()
    } else {
        auth_mw::json_unauthorized()
    };
    append_set_cookie(&mut resp, clear_grant_cookie(secure_cookies));
    // Don't let HTML caches hold a stale login redirect.
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

/// True when the session has exceeded its absolute lifetime cap. `cap_secs == 0` disables the check.
fn session_expired(created_at: i64, now: i64, cap_secs: u64) -> bool {
    cap_secs > 0 && now - created_at > cap_secs as i64
}

/// Audit UUID = `SHA-256(handle)[..16]` (hashed so logs don't leak the cookie secret), patched to v8 per RFC 9562.
fn handle_to_uuid(handle: &GrantHandle) -> uuid::Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(handle.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::{is_public_path, session_expired};

    // No-auth loopback mode: the literal `noauth` token must be refused and the
    // per-process boot token accepted, so a foreign page cannot forge a POST.
    #[tokio::test]
    async fn noauth_mode_rejects_the_literal_token_and_accepts_the_boot_token() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::routing::post;
        use axum::Router;
        use tower::ServiceExt;

        let pool = crate::db::open_test_pool().await;
        let (mut state, _chans) = crate::server::AppState::for_test(pool);
        let mut config = crate::config::Config::default();
        config.server.admin_token = None;
        config.server.no_auth_loopback_acknowledged = true;
        state.config = std::sync::Arc::new(config);
        let boot_token = state.noauth_csrf_token.to_string();

        let app = Router::new()
            .route("/web/projects/", post(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                crate::middleware::CsrfConfig {
                    max_body_size: 64 * 1024,
                },
                crate::middleware::csrf_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                state,
                super::web_auth_middleware,
            ));

        let submit = |body: String| {
            app.clone().oneshot(
                Request::post("/web/projects/")
                    .header("host", "localhost")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        let literal = submit("csrf_token=noauth".to_string()).await.unwrap();
        assert_eq!(literal.status(), StatusCode::FORBIDDEN);

        let minted = submit(format!("csrf_token={boot_token}")).await.unwrap();
        assert_eq!(minted.status(), StatusCode::OK);
    }

    /// A no-auth app routing `/`, `/health` and `/web/projects/` to 200, behind
    /// the web auth middleware.
    async fn noauth_app(configure: impl FnOnce(&mut crate::config::Config)) -> axum::Router {
        use axum::http::StatusCode;
        use axum::routing::get;

        let pool = crate::db::open_test_pool().await;
        let (mut state, _chans) = crate::server::AppState::for_test(pool);
        let mut config = crate::config::Config::default();
        config.server.admin_token = None;
        config.server.no_auth_loopback_acknowledged = true;
        configure(&mut config);
        state.config = std::sync::Arc::new(config);

        axum::Router::new()
            .route("/", get(|| async { StatusCode::OK }))
            .route("/health", get(|| async { StatusCode::OK }))
            .route("/web/projects/", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                state,
                super::web_auth_middleware,
            ))
    }

    async fn send(
        app: &axum::Router,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> axum::response::Response {
        use tower::ServiceExt;

        let mut req = axum::http::Request::get(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        app.clone()
            .oneshot(req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn noauth_foreign_host_is_forbidden() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        for host in [
            "evil.example",
            "evil.example:3000",
            "localhost.",
            "",
            "user@evil.example",
        ] {
            let res = send(&app, "/web/projects/", &[("host", host)]).await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "host {host:?}");
        }
        let res = send(&app, "/web/projects/", &[("host", "evil.example")]).await;
        assert_eq!(res.headers()["content-type"], "text/plain; charset=utf-8");
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"forbidden host");

        // Every Host value must be allowed, not just the first.
        let res = send(
            &app,
            "/web/projects/",
            &[("host", "localhost"), ("host", "evil.example")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn noauth_loopback_hosts_are_allowed() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        for host in [
            "localhost",
            "LOCALHOST:3000",
            "127.0.0.1:3000",
            "[::1]:3000",
            "user@localhost:3000",
        ] {
            let res = send(&app, "/web/projects/", &[("host", host)]).await;
            assert_eq!(res.status(), StatusCode::OK, "host {host:?}");
        }
    }

    #[tokio::test]
    async fn noauth_bind_and_external_url_hosts_are_allowed() {
        use axum::http::StatusCode;

        let app = noauth_app(|c| {
            c.server.bind = "127.0.0.2:3000".to_string();
            c.server.external_url = Some("http://Stackpit.Test:8080/".to_string());
        })
        .await;
        for host in [
            "127.0.0.2",
            "127.0.0.2:9999",
            "stackpit.test",
            "STACKPIT.TEST:1",
        ] {
            let res = send(&app, "/web/projects/", &[("host", host)]).await;
            assert_eq!(res.status(), StatusCode::OK, "host {host:?}");
        }

        let app = noauth_app(|c| c.server.bind = "[::2]:3000".to_string()).await;
        let res = send(&app, "/web/projects/", &[("host", "[::2]:3000")]).await;
        assert_eq!(res.status(), StatusCode::OK);

        // A wildcard bind allows its literal address, nothing more.
        let app = noauth_app(|c| {
            c.server.bind = "0.0.0.0:3000".to_string();
            c.server.external_url = Some("not a url".to_string());
        })
        .await;
        let res = send(&app, "/web/projects/", &[("host", "0.0.0.0:3000")]).await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = send(&app, "/web/projects/", &[("host", "192.168.1.10:3000")]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn noauth_missing_host_is_forbidden() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        let res = send(&app, "/web/projects/", &[]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn noauth_uri_authority_overrides_host() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        let res = send(
            &app,
            "http://evil.example/web/projects/",
            &[("host", "localhost")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let res = send(
            &app,
            "http://localhost:3000/web/projects/",
            &[("host", "evil.example")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn noauth_ignores_x_forwarded_host() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        for header in ["x-forwarded-host", "forwarded"] {
            let value = if header == "forwarded" {
                "host=localhost"
            } else {
                "localhost"
            };
            let res = send(
                &app,
                "/web/projects/",
                &[("host", "evil.example"), (header, value)],
            )
            .await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{header}");
        }
    }

    #[tokio::test]
    async fn noauth_health_is_host_checked() {
        use axum::http::StatusCode;

        let app = noauth_app(|_| {}).await;
        let res = send(&app, "/health", &[("host", "evil.example")]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = send(&app, "/health", &[("host", "localhost")]).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn token_mode_does_not_check_host() {
        use axum::http::StatusCode;

        let app = noauth_app(|c| {
            c.server.admin_token = Some(secrecy::SecretString::from("t".repeat(32)));
            c.server.no_auth_loopback_acknowledged = false;
        })
        .await;
        let res = send(
            &app,
            "/web/projects/",
            &[
                ("host", "evil.example"),
                ("authorization", &format!("Bearer {}", "t".repeat(32))),
            ],
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = send(&app, "/health", &[("host", "evil.example")]).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn resolve_active_org_reads_personal_org_and_backfills_when_missing() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let u = crate::queries::users::upsert_from_oidc(&pool, "https://idp", "sub-mw", None, None)
            .await
            .unwrap();

        // Pre-existing session without a personal org: fallback creates it once.
        let headers = axum::http::HeaderMap::new();
        let active = super::resolve_session_active_org(&pool, &pool, u.user_id, &headers, None)
            .await
            .unwrap();
        let personal = crate::queries::orgs::personal_org_id(&pool, u.user_id)
            .await
            .unwrap()
            .expect("fallback must create the personal org");
        assert_eq!(active.session_org_id, personal);
        assert_eq!(active.role, Some(crate::orgs::Role::Owner));

        // Once it exists, the read-only path resolves the same org.
        let active2 = super::resolve_session_active_org(&pool, &pool, u.user_id, &headers, None)
            .await
            .unwrap();
        assert_eq!(active2.session_org_id, personal);
        assert_eq!(active2.role, Some(crate::orgs::Role::Owner));
        // Name and memberships both come off rows already loaded here, so neither
        // the chrome indicator nor cross-org scope resolution costs an extra query.
        assert_eq!(active2.org_name.as_deref(), Some("Personal"));
        assert_eq!(
            active2.memberships,
            vec![(personal, crate::orgs::Role::Owner)]
        );
    }

    #[tokio::test]
    async fn resolve_active_org_fails_closed_on_db_error() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let u =
            crate::queries::users::upsert_from_oidc(&pool, "https://idp", "sub-err", None, None)
                .await
                .unwrap();
        pool.close().await;

        let headers = axum::http::HeaderMap::new();
        let res = super::resolve_session_active_org(&pool, &pool, u.user_id, &headers, None).await;
        assert!(
            res.is_err(),
            "a DB error must propagate, not fabricate a membership"
        );
    }

    // The read pool runs with `query_only = ON`, so any write on these paths
    // would be a runtime failure rather than a slow query.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn active_org_hot_path_runs_without_writing() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let u = crate::queries::users::upsert_from_oidc(&pool, "https://idp", "sub-ro", None, None)
            .await
            .unwrap();
        crate::queries::orgs::ensure_personal_org(&pool, u.user_id)
            .await
            .unwrap();

        sqlx::query("PRAGMA query_only = ON")
            .execute(&pool)
            .await
            .unwrap();
        let headers = axum::http::HeaderMap::new();
        let active = super::resolve_session_active_org(&pool, &pool, u.user_id, &headers, None)
            .await
            .expect("the hot path must not write");
        assert_eq!(active.role, Some(crate::orgs::Role::Owner));
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn grant_lookup_runs_without_writing() {
        use crate::oidc::grants::{self, NewGrant};
        use crate::util::crypto::SecretEncryptor;

        let pool = crate::queries::test_helpers::open_test_db().await;
        let u = crate::queries::users::upsert_from_oidc(&pool, "https://idp", "sub-gr", None, None)
            .await
            .unwrap();
        let encryptor = SecretEncryptor::from_config_or_env(Some(&secrecy::SecretString::from(
            "11".repeat(32),
        )))
        .unwrap()
        .expect("a key was supplied");
        let handle = grants::insert(
            &pool,
            &encryptor,
            &NewGrant {
                user_id: u.user_id,
                iss: "https://idp",
                sub: "sub-gr",
                sid: None,
                access_token: "at",
                access_exp: chrono::Utc::now().timestamp() + 3600,
                refresh_token: None,
                refresh_exp: None,
                id_token: "it",
                offline: false,
            },
        )
        .await
        .unwrap();

        let mut headers = axum::http::HeaderMap::new();
        let cookie = format!(
            "{}={}",
            crate::oidc::cookies::grant_cookie_name(false),
            handle.to_hex()
        );
        headers.insert("cookie", cookie.parse().unwrap());

        sqlx::query("PRAGMA query_only = ON")
            .execute(&pool)
            .await
            .unwrap();
        let record = grants::resolve_from_headers(&headers, false, &encryptor, &pool)
            .await
            .expect("grant lookup must not write");
        assert_eq!(record.user_id, u.user_id);
    }

    /// An OIDC-enabled app over `pool` with one grant for `sub`, routing
    /// `/web/projects/` to a handler that echoes the authenticated `sub` and
    /// `/web/logout` to a stub, behind the web auth and CSRF middleware.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    struct GrantApp {
        pool: crate::db::DbPool,
        app: axum::Router,
        handle: crate::oidc::grants::GrantHandle,
        encryptor: std::sync::Arc<crate::util::crypto::SecretEncryptor>,
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    impl GrantApp {
        async fn new(sub: &str, access_exp: i64, refresh_token: Option<&str>) -> Self {
            use super::AuthContext;
            use crate::oidc::discovery::{OidcReady, OidcSlot};
            use crate::oidc::grants::{self, NewGrant};
            use crate::util::crypto::SecretEncryptor;
            use axum::http::StatusCode;
            use axum::routing::{get, post};
            use axum::{Extension, Router};

            let pool = crate::queries::test_helpers::open_test_db().await;
            let u = crate::queries::users::upsert_from_oidc(&pool, "https://idp", sub, None, None)
                .await
                .unwrap();
            let encryptor = std::sync::Arc::new(
                SecretEncryptor::from_config_or_env(Some(&secrecy::SecretString::from(
                    "11".repeat(32),
                )))
                .unwrap()
                .expect("a key was supplied"),
            );
            let handle = grants::insert(
                &pool,
                &encryptor,
                &NewGrant {
                    user_id: u.user_id,
                    iss: "https://idp",
                    sub,
                    sid: None,
                    access_token: "opaque-token-for-another-audience",
                    access_exp,
                    refresh_token,
                    refresh_exp: None,
                    id_token: "it",
                    offline: false,
                },
            )
            .await
            .unwrap();

            let (mut state, _chans) = crate::server::AppState::for_test(pool.clone());
            // Parsed, not `Config::default()`: the derived default zeroes the TTL fields.
            let config: crate::config::Config = toml::from_str(
                r#"
                [auth.oauth]
                issuer_url = "https://idp"
                client_id = "stackpit"
                client_secret = "s"
                redirect_uri = "https://sp/web/auth/callback"
                "#,
            )
            .unwrap();
            state.config = std::sync::Arc::new(config);
            state.encryptor = Some(encryptor.clone());
            state.oidc = OidcSlot::ready(OidcReady {
                client: std::sync::Arc::new(crate::oidc::client::OidcClient::for_test(
                    "stackpit",
                    oidc_relying_party::discovery::DiscoveryHandle::fixed(
                        crate::oidc::client::test_discovery("https://idp"),
                        stackpit_auth::JwksCache::new(
                            reqwest::Client::new(),
                            url::Url::parse("https://idp/.well-known/jwks.json").unwrap(),
                            crate::oidc::client::jwks_cache_config(60),
                        ),
                    ),
                )),
            });

            let app = Router::new()
                .route(
                    "/web/projects/",
                    get(|Extension(ctx): Extension<AuthContext>| async move {
                        match ctx {
                            AuthContext::User { sub, .. } => sub,
                            _ => String::new(),
                        }
                    }),
                )
                .route("/web/logout", post(|| async { StatusCode::OK }))
                .layer(axum::middleware::from_fn_with_state(
                    crate::middleware::CsrfConfig {
                        max_body_size: 64 * 1024,
                    },
                    crate::middleware::csrf_middleware,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    state,
                    super::web_auth_middleware,
                ));
            Self {
                pool,
                app,
                handle,
                encryptor,
            }
        }

        fn grant_cookie(&self) -> String {
            format!(
                "{}={}",
                crate::oidc::cookies::grant_cookie_name(false),
                self.handle.to_hex()
            )
        }

        async fn csrf_token(&self) -> String {
            crate::oidc::grants::load(&self.pool, &self.encryptor, &self.handle)
                .await
                .unwrap()
                .expect("grant row")
                .csrf_token
                .clone()
        }

        async fn post_logout(&self, body: String) -> axum::response::Response {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            self.app
                .clone()
                .oneshot(
                    Request::post("/web/logout")
                        .header("accept", "text/html")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .header("cookie", self.grant_cookie())
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }

        async fn get_projects(&self) -> axum::response::Response {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            self.app
                .clone()
                .oneshot(
                    Request::get("/web/projects/")
                        .header("accept", "text/html")
                        .header("cookie", self.grant_cookie())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        }

        async fn set_last_used_at(&self, value: i64) {
            sqlx::query("UPDATE oidc_grants SET last_used_at = ?1 WHERE handle = ?2")
                .bind(value)
                .bind(self.handle.db_key().as_slice())
                .execute(&self.pool)
                .await
                .unwrap();
        }

        async fn last_used_at(&self) -> Option<i64> {
            sqlx::query_scalar("SELECT last_used_at FROM oidc_grants WHERE handle = ?1")
                .bind(self.handle.db_key().as_slice())
                .fetch_optional(&self.pool)
                .await
                .unwrap()
        }
    }

    // The grant row is the session: an access token no resource-server gate
    // would accept (opaque, wrong audience) still authenticates the browser.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn web_request_authenticates_from_grant_without_bearer_gate() {
        use axum::http::StatusCode;

        let t = GrantApp::new("sub-own", chrono::Utc::now().timestamp() + 3600, None).await;
        let res = t.get_projects().await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"sub-own");
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn logout_requires_the_grant_csrf_token() {
        use axum::http::StatusCode;

        let t = GrantApp::new("sub-logout", chrono::Utc::now().timestamp() + 3600, None).await;

        let missing = t.post_logout(String::new()).await;
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);

        let wrong = t
            .post_logout(format!("csrf_token={}", "0".repeat(32)))
            .await;
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        let token = t.csrf_token().await;
        let ok = t.post_logout(format!("csrf_token={token}")).await;
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn idle_grant_is_forgotten_and_redirected_to_login() {
        use axum::http::StatusCode;

        let now = chrono::Utc::now().timestamp();
        let t = GrantApp::new("sub-idle", now + 3600, Some("rt")).await;
        t.set_last_used_at(now - 8 * 24 * 3600).await;

        let res = t.get_projects().await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers()["location"], "/web/login");
        assert_eq!(t.last_used_at().await, None, "the grant row must be gone");
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn a_request_bumps_last_used_at_once_it_is_older_than_the_touch_interval() {
        use axum::http::StatusCode;

        let now = chrono::Utc::now().timestamp();
        let t = GrantApp::new("sub-stale", now + 3600, None).await;
        t.set_last_used_at(now - 120).await;

        assert_eq!(t.get_projects().await.status(), StatusCode::OK);
        assert!(t.last_used_at().await.unwrap() >= now);
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn a_request_leaves_a_recently_used_grant_untouched() {
        use axum::http::StatusCode;

        let now = chrono::Utc::now().timestamp();
        let t = GrantApp::new("sub-recent", now + 3600, None).await;
        t.set_last_used_at(now - 10).await;

        assert_eq!(t.get_projects().await.status(), StatusCode::OK);
        assert_eq!(t.last_used_at().await, Some(now - 10));
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test]
    async fn expired_access_token_without_refresh_token_ends_the_session() {
        use axum::http::StatusCode;

        let now = chrono::Utc::now().timestamp();
        let t = GrantApp::new("sub-norefresh", now - 1, None).await;

        let res = t.get_projects().await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers()["location"], "/web/login");
        assert_eq!(t.last_used_at().await, None, "the grant row must be gone");
    }

    #[test]
    fn session_not_expired_strictly_under_cap() {
        // elapsed < cap: not yet expired
        assert!(!session_expired(1000, 1000 + 3599, 3600));
    }

    #[test]
    fn session_expired_just_over_cap() {
        // elapsed > cap: expired
        assert!(session_expired(1000, 1000 + 3601, 3600));
    }

    #[test]
    fn session_at_boundary_not_expired() {
        // elapsed == cap: exactly at boundary, not yet expired
        assert!(!session_expired(0, 3600, 3600));
    }

    #[test]
    fn cap_zero_disables_expiry() {
        // cap == 0 disables the check
        assert!(!session_expired(0, i64::MAX, 0));
    }

    #[test]
    fn only_pre_session_oauth_paths_are_public() {
        for p in [
            "/web/login",
            "/health",
            "/metrics",
            "/web/_assets/style.css",
            "/web/auth/login",
            "/web/auth/callback",
            "/web/auth/backchannel-logout",
            "/web/auth/account-deletion",
            "/web/lang/de",
        ] {
            assert!(is_public_path(p), "{p} must be public");
        }
        // Gated: logout still runs the gate to resolve + tear down the caller's
        // own session. A blanket `/web/auth/` match here once broke OIDC logout.
        // /api/0/ lives on the ingest listener only; exempting it here would be
        // a silent bypass if such a route were ever mounted on the admin app.
        for p in [
            "/web/logout",
            "/web/auth/logout",
            "/web/projects/",
            "/web/settings/integrations/",
            "/api/0/organizations/o/releases",
            "/api/0/projects/o/p",
        ] {
            assert!(!is_public_path(p), "{p} must be gated");
        }
    }
}
