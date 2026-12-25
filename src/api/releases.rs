use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::server::AppState;

use super::ApiError;
use crate::extractors::ReadPool;

#[derive(Deserialize)]
pub struct CreateReleaseRequest {
    pub version: String,
    /// sentry-cli sends slugs as strings and numeric IDs as integers,
    /// so we accept arbitrary JSON values and parse them ourselves.
    #[serde(default)]
    pub projects: Vec<serde_json::Value>,
    #[serde(default, rename = "dateReleased")]
    pub date_released: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateReleaseRequest {
    #[serde(default)]
    pub refs: Vec<CommitRef>,
    #[serde(default)]
    pub commits: Vec<ReleaseCommit>,
    #[serde(default, rename = "dateReleased")]
    pub date_released: Option<String>,
}

#[derive(Deserialize)]
pub struct ReleaseCommit {
    #[serde(default)]
    pub id: String,
}

#[derive(Deserialize)]
pub struct CommitRef {
    #[serde(default)]
    #[allow(dead_code)]
    pub repository: String,
    #[serde(default)]
    pub commit: String,
}

fn parse_date_released(date: Option<&str>) -> Result<Option<i64>, ApiError> {
    date.map(|s| {
        chrono::DateTime::parse_from_rfc3339(s)
            .map(|dt| dt.timestamp())
            .map_err(|_| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "dateReleased must be an RFC 3339 timestamp",
                )
            })
    })
    .transpose()
}

/// POST /api/0/projects/{org}/{project_slug}/releases/
pub async fn create_project_scoped(
    State(state): State<AppState>,
    Path((_org, _project)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<CreateReleaseRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    create_inner(state, headers, body).await
}

/// POST /api/0/organizations/{org}/releases/
pub async fn create(
    State(state): State<AppState>,
    Path(_org): Path<String>,
    headers: HeaderMap,
    Json(body): Json<CreateReleaseRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    create_inner(state, headers, body).await
}

async fn create_inner(
    state: AppState,
    headers: HeaderMap,
    body: CreateReleaseRequest,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let key_project_id = super::validate_api_key(&state.pool, &headers, "sourcemap").await?;
    if body.version.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "version is required",
        ));
    }
    crate::queries::check_len("version", &body.version)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    if body.projects.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "at least one project is required",
        ));
    }
    let date_released = parse_date_released(body.date_released.as_deref())?;

    // Each project must match the key's project.
    for project_val in &body.projects {
        let project_id: u64 = project_val
            .as_u64()
            .or_else(|| project_val.as_str().and_then(|s| s.parse().ok()))
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("invalid project id: {project_val}"),
                )
            })?;

        if project_id != key_project_id {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "API key not valid for this project",
            ));
        }
    }

    let info = crate::queries::releases::ReleaseUpsert {
        version: &body.version,
        commit_sha: None,
        date_released,
        first_event: None,
        last_event: None,
        new_groups: 0,
    };
    crate::queries::releases::upsert_release(&state.writer_pool, key_project_id, &info)
        .await
        .map_err(ApiError::internal)?;

    let now = chrono::Utc::now().to_rfc3339();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "version": body.version,
            "dateCreated": now,
        })),
    ))
}

/// PUT /api/0/projects/{org}/{project_slug}/releases/{version}/
pub async fn update_project_scoped(
    State(state): State<AppState>,
    ReadPool(pool): ReadPool,
    Path((_org, _project, version)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(body): Json<UpdateReleaseRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    update_inner(state, pool, version, headers, body).await
}

/// PUT /api/0/organizations/{org}/releases/{version}/
pub async fn update(
    State(state): State<AppState>,
    ReadPool(pool): ReadPool,
    Path((_org, version)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<UpdateReleaseRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    update_inner(state, pool, version, headers, body).await
}

async fn update_inner(
    state: AppState,
    pool: crate::db::DbPool,
    version: String,
    headers: HeaderMap,
    body: UpdateReleaseRequest,
) -> Result<Json<serde_json::Value>, ApiError> {
    let key_project_id = super::validate_api_key(&state.pool, &headers, "sourcemap").await?;
    let date_released = parse_date_released(body.date_released.as_deref())?;
    if crate::queries::releases::get_release(&pool, key_project_id, &version)
        .await
        .map_err(ApiError::internal)?
        .is_none()
    {
        return Err(ApiError::not_found("release not found"));
    }

    // sentry-cli lists commits newest first, so the first one is HEAD.
    let commit_sha = body
        .refs
        .first()
        .map(|r| r.commit.as_str())
        .or_else(|| body.commits.first().map(|c| c.id.as_str()))
        .filter(|sha| !sha.trim().is_empty());
    let info = crate::queries::releases::ReleaseUpsert {
        version: &version,
        commit_sha,
        date_released,
        first_event: None,
        last_event: None,
        new_groups: 0,
    };
    crate::queries::releases::upsert_release(&state.writer_pool, key_project_id, &info)
        .await
        .map_err(ApiError::internal)?;

    let now = chrono::Utc::now().to_rfc3339();
    Ok(Json(json!({
        "version": version,
        "dateCreated": now,
        "dateReleased": body.date_released,
    })))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::db::{sql, DbPool};
    use crate::queries::releases::get_release;
    use crate::queries::types::Release;

    const TOKEN: &str = "spk_test_releases_token";
    const DATE: &str = "2026-12-23T09:08:17.123456789Z";
    const DATE_TS: i64 = 1_798_016_897;

    async fn setup() -> AppState {
        let pool = crate::queries::test_helpers::open_test_db().await;
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, source) VALUES (1, 'manual')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(TOKEN));
        crate::queries::api_keys::create_api_key(&pool, 1, "sourcemap", &hash, "spk_test")
            .await
            .unwrap();
        AppState::for_test(pool).0
    }

    async fn send(
        state: &AppState,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/0/organizations/default/releases{path}"))
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = crate::api::sentry_api_routes()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn release(pool: &DbPool, version: &str) -> Option<Release> {
        get_release(pool, 1, version).await.unwrap()
    }

    #[tokio::test]
    async fn finalize_stores_the_date() {
        let state = setup().await;
        let new = json!({ "version": "v1", "projects": ["1"], "dateStarted": DATE });
        assert_eq!(send(&state, "POST", "", new).await.0, StatusCode::CREATED);
        assert_eq!(
            release(&state.pool, "v1").await.unwrap().date_released,
            None
        );

        let finalize = json!({ "projects": ["1"], "dateReleased": DATE });
        let (status, body) = send(&state, "PUT", "/v1", finalize).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["dateReleased"], DATE);
        assert_eq!(
            release(&state.pool, "v1").await.unwrap().date_released,
            Some(DATE_TS)
        );

        let refs = json!({ "refs": [
            { "repository": "app", "commit": "abc123", "previousCommit": null }
        ] });
        let (status, body) = send(&state, "PUT", "/v1", refs).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["dateReleased"].is_null());
        let stored = release(&state.pool, "v1").await.unwrap();
        assert_eq!(stored.commit_sha.as_deref(), Some("abc123"));
        assert_eq!(stored.date_released, Some(DATE_TS));

        let new = json!({ "version": "v2", "projects": [1], "dateReleased": DATE });
        assert_eq!(send(&state, "POST", "", new).await.0, StatusCode::CREATED);
        assert_eq!(
            release(&state.pool, "v2").await.unwrap().date_released,
            Some(DATE_TS)
        );

        let bad = json!({ "version": "v3", "projects": [1], "dateReleased": "yesterday" });
        assert_eq!(
            send(&state, "POST", "", bad.clone()).await.0,
            StatusCode::BAD_REQUEST
        );
        assert!(release(&state.pool, "v3").await.is_none());
        assert_eq!(
            send(&state, "PUT", "/v1", bad).await.0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn unknown_release_is_404() {
        let state = setup().await;
        crate::queries::test_helpers::insert_test_release(
            &state.pool,
            2,
            "other",
            None,
            None,
            None,
            1_000,
        )
        .await;
        for version in ["missing", "other"] {
            let (status, _) = send(
                &state,
                "PUT",
                &format!("/{version}"),
                json!({ "dateReleased": DATE }),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{version}");
            assert!(release(&state.pool, version).await.is_none(), "{version}");
        }
    }

    /// True when the release row was inserted and never updated.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    async fn written_once(pool: &DbPool, _before: i64) -> bool {
        sqlx::query_scalar("SELECT xmax::text = '0' FROM releases")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[cfg(feature = "sqlite")]
    async fn written_once(pool: &DbPool, before: i64) -> bool {
        writes(pool).await == before + 1
    }

    #[cfg(feature = "sqlite")]
    async fn writes(pool: &DbPool) -> i64 {
        sqlx::query_scalar("SELECT total_changes()")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    async fn writes(_pool: &DbPool) -> i64 {
        0
    }

    #[tokio::test]
    async fn create_with_repeated_projects_writes_once() {
        let state = setup().await;
        let before = writes(&state.pool).await;
        let repeated = json!({ "version": "v1", "projects": [1, "1", 1] });
        assert_eq!(
            send(&state, "POST", "", repeated).await.0,
            StatusCode::CREATED
        );
        assert!(written_once(&state.pool, before).await);

        let mixed = json!({ "version": "v2", "projects": [1, 2] });
        assert_eq!(
            send(&state, "POST", "", mixed).await.0,
            StatusCode::FORBIDDEN
        );
        assert!(release(&state.pool, "v2").await.is_none());
    }

    #[tokio::test]
    async fn create_bounds_the_version() {
        let state = setup().await;
        for (len, status) in [(201, StatusCode::BAD_REQUEST), (200, StatusCode::CREATED)] {
            let version = "v".repeat(len);
            let new = json!({ "version": version, "projects": [1] });
            assert_eq!(send(&state, "POST", "", new).await.0, status, "{len}");
            assert_eq!(
                release(&state.pool, &version).await.is_some(),
                status == StatusCode::CREATED
            );
        }
    }

    #[tokio::test]
    async fn set_commits_stores_the_head_commit() {
        let state = setup().await;
        let new = json!({ "version": "v1", "projects": [1] });
        assert_eq!(send(&state, "POST", "", new).await.0, StatusCode::CREATED);

        let commits = json!([{ "id": "head", "message": "b" }, { "id": "parent" }]);
        for (body, expected) in [
            (json!({ "commits": commits }), "head"),
            (
                json!({ "refs": [{ "commit": "ref" }], "commits": commits }),
                "ref",
            ),
            (json!({ "commits": [{ "id": " " }] }), "ref"),
        ] {
            assert_eq!(send(&state, "PUT", "/v1", body).await.0, StatusCode::OK);
            let stored = release(&state.pool, "v1").await.unwrap();
            assert_eq!(stored.commit_sha.as_deref(), Some(expected));
        }
    }
}
