use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::db::DbPool;
use crate::server::AppState;

pub mod alerts;
pub mod events;
pub mod issues;
pub mod projects;
pub mod releases;
pub mod sourcemaps;

/// `Json<_>` buffers the body before the handler checks the API key.
const JSON_BODY_LIMIT: usize = 1024 * 1024;

/// Sentry-compatible API routes (projects, releases) with per-project API key auth.
/// Registered without trailing slashes; `NormalizePathLayer` (see `server.rs`) trims
/// the trailing slash Sentry SDKs send so both forms match.
pub fn sentry_api_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/0/projects/{org}/{project_slug}",
            get(projects::sentry_get),
        )
        .route(
            "/api/0/organizations/{org}/releases",
            post(releases::create),
        )
        .route(
            "/api/0/projects/{org}/{project_slug}/releases",
            post(releases::create_project_scoped),
        )
        .route(
            "/api/0/organizations/{org}/releases/{version}",
            put(releases::update),
        )
        .route(
            "/api/0/projects/{org}/{project_slug}/releases/{version}",
            put(releases::update_project_scoped),
        )
        .route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT))
}

/// Source map upload routes, apart from [`sentry_api_routes`] because they get a longer timeout.
/// `chunk-upload` sits after the `route_layer` so it keeps the 64 MiB limit from `server.rs`.
pub fn sentry_upload_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/0/organizations/{org}/artifactbundle/assemble",
            post(sourcemaps::assemble),
        )
        .route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT))
        .route(
            "/api/0/organizations/{org}/chunk-upload",
            get(sourcemaps::chunk_upload_config).post(sourcemaps::chunk_upload),
        )
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/projects/", get(projects::list))
        .route(
            "/api/v1/projects/{project_id}/issues/",
            get(issues::list_for_project),
        )
        .route(
            "/api/v1/projects/{project_id}/events/",
            get(events::list_for_project),
        )
        .route(
            "/api/v1/issues/{fingerprint}/",
            get(issues::get).put(issues::update_status),
        )
        .route(
            "/api/v1/issues/{fingerprint}/events/",
            get(events::list_for_issue),
        )
        .route(
            "/api/v1/issues/{fingerprint}/events/latest/",
            get(events::latest_for_issue),
        )
        .route("/api/v1/events/{event_id}/", get(events::get))
        .route(
            "/api/v1/alerts/rules",
            get(alerts::list_rules).post(alerts::create_rule),
        )
        .route(
            "/api/v1/alerts/rules/{id}",
            put(alerts::update_rule).delete(alerts::delete_rule),
        )
        .route(
            "/api/v1/digests",
            get(alerts::list_digests).post(alerts::create_digest),
        )
        .route(
            "/api/v1/digests/{id}",
            put(alerts::update_digest).delete(alerts::delete_digest),
        )
}

/// Validate an API key from the Authorization header.
/// Returns the associated project_id, a 401 for a bad key, or a 500 when the lookup fails.
pub async fn validate_api_key(
    pool: &DbPool,
    headers: &HeaderMap,
    scope: &str,
) -> Result<u64, ApiError> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        // RFC 7235: the auth scheme is case-insensitive ("Bearer"/"bearer"/...).
        .and_then(|s| {
            let (scheme, token) = s.split_at_checked(7)?;
            scheme.eq_ignore_ascii_case("Bearer ").then_some(token)
        })
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let token = match token {
        Some(t) => t,
        None => {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "authentication required",
            ))
        }
    };

    // Hash the presented token once; keep the raw 32-byte digest so every
    // code path compares the same number of bytes.
    let hash_bytes = Sha256::digest(token.as_bytes());
    let hash_hex = hex::encode(hash_bytes);

    // Equalizes only the in-process compare across hit/miss. Does NOT mask the DB lookup,
    // which dominates and isn't constant-time; keys are `spk_` plus 128 random
    // bits, so a compare-timing oracle isn't practically exploitable regardless.
    let dummy = Sha256::digest(b"stackpit-dummy-api-key-for-timing");
    let hash_slice: &[u8] = hash_bytes.as_ref();
    let dummy_slice: &[u8] = dummy.as_ref();

    let row = crate::queries::api_keys::get_api_key_by_hash(pool, &hash_hex, scope).await;

    match row {
        Ok(Some(info)) => {
            // SQL `WHERE key_hash = ? AND scope = ?` already narrowed to the
            // unique credential; no Rust-side recheck needed.
            Ok(info.project_id)
        }
        Ok(None) => {
            // Wrong hash or wrong scope: the SQL filter rejects both. Match the
            // hit path's compare cost.
            let _equal: bool = hash_slice.ct_eq(dummy_slice).into();
            Err(ApiError::new(StatusCode::UNAUTHORIZED, "invalid API key"))
        }
        Err(e) => Err(ApiError::internal(e)),
    }
}

/// JSON API error. Serializes to the canonical `{"detail": ...}` body with a
/// status code and implements `IntoResponse`, so handlers return
/// `Result<_, ApiError>` and use `?`.
pub struct ApiError {
    status: StatusCode,
    detail: String,
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    /// Generic 500 to the client; logs the real cause.
    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!("API internal error: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }
}

impl axum::response::IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        (self.status, Json(json!({ "detail": self.detail }))).into_response()
    }
}

/// Resolve a bare fingerprint to the one project the caller may see it in.
/// Issues are keyed by `(project_id, fingerprint)`, so the same fingerprint can
/// exist in several projects; anything but exactly one visible hit is a 404.
pub(crate) async fn resolve_issue_project(
    active: &crate::orgs::extractor::ActiveOrg,
    pool: &DbPool,
    fingerprint: &str,
) -> Result<(u64, crate::orgs::extractor::ProjectScope), ApiError> {
    let candidates = crate::queries::orgs::projects_of_fingerprint(pool, fingerprint)
        .await
        .map_err(ApiError::internal)?;
    let mut visible = Vec::new();
    for pid in candidates {
        if let Ok(scope) = crate::orgs::extractor::require_project_scope(active, pool, pid).await {
            visible.push((pid as u64, scope));
        }
    }
    match visible.len() {
        1 => Ok(visible.pop().expect("one element")),
        _ => Err(ApiError::not_found("issue not found")),
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;

    use super::*;

    #[tokio::test]
    async fn api_key_lookup_failure_is_500() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer spk_unknown".parse().unwrap());

        let status = |e: ApiError| e.into_response().status();
        let unknown = validate_api_key(&pool, &headers, "sourcemap").await;
        assert_eq!(status(unknown.unwrap_err()), StatusCode::UNAUTHORIZED);

        pool.close().await;
        let failed = validate_api_key(&pool, &headers, "sourcemap").await;
        assert_eq!(
            status(failed.unwrap_err()),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
