use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::db::DbPool;
use crate::ingest::sourcemap;
use crate::server::AppState;

// Request limits (sync with chunk_upload_config maxRequestSize)
const MAX_CHUNK_FIELDS: usize = 128;
const MAX_CHUNK_TOTAL_BYTES: usize = 32 * 1024 * 1024;

static ASSEMBLE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// GET /api/0/organizations/{org}/chunk-upload/ returns upload config.
pub async fn chunk_upload_config(
    State(state): State<AppState>,
    Path(org): Path<String>,
    req: axum::http::Request<axum::body::Body>,
) -> Result<impl IntoResponse, super::ApiError> {
    super::validate_api_key(&state.pool, req.headers(), "sourcemap").await?;
    Ok(Json(json!({
        "url": format!("/api/0/organizations/{org}/chunk-upload/"),
        "chunkSize": 8_388_608,
        "chunksPerRequest": 64,
        "maxFileSize": sourcemap::MAX_BUNDLE_TOTAL_BYTES,
        "maxRequestSize": 33_554_432,
        "concurrency": 1,
        "hashAlgorithm": "sha1",
        "accept": [
            "debug_files",
            "release_files",
            "pdbs",
            "sources",
            "bcsymbolmaps",
            "il2cpp",
            "portablepdbs",
            "artifact_bundles"
        ]
    })))
}

/// `POST /api/0/organizations/{org}/chunk-upload/`
///
/// Accepts multipart uploads of binary chunks. Each chunk is stored
/// keyed by its SHA1 checksum for later assembly.
pub async fn chunk_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, super::ApiError> {
    let key_project_id = super::validate_api_key(&state.pool, &headers, "sourcemap").await?;
    let pool = &state.sourcemap_pool;
    let mut count = 0u32;
    let mut total_bytes: usize = 0;

    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if count as usize >= MAX_CHUNK_FIELDS {
                    tracing::warn!(
                        "chunk-upload field limit reached ({MAX_CHUNK_FIELDS}), rejecting request"
                    );
                    return Err(super::ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "too many multipart fields",
                    ));
                }

                let data = field.bytes().await.map_err(|e| {
                    super::ApiError::new(
                        StatusCode::BAD_REQUEST,
                        format!("failed to read chunk: {e}"),
                    )
                })?;

                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_CHUNK_TOTAL_BYTES {
                    tracing::warn!(
                        "chunk-upload byte limit reached ({total_bytes} > {MAX_CHUNK_TOTAL_BYTES})"
                    );
                    return Err(super::ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request body too large",
                    ));
                }

                let checksum = sourcemap::sha1_hex(&data);
                sourcemap::store_chunk(pool, &checksum, &data, key_project_id)
                    .await
                    .map_err(|e| {
                        tracing::error!("store chunk: {e}");
                        super::ApiError::internal(e)
                    })?;

                count += 1;
            }
            Ok(None) => break,
            Err(e) => {
                tracing::warn!("multipart parse error: {e}");
                return Err(super::ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("failed to read chunk: {e}"),
                ));
            }
        }
    }

    tracing::debug!("stored {count} chunks ({total_bytes} bytes)");
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
pub struct AssembleRequest {
    pub checksum: Option<String>,
    pub chunks: Vec<String>,
    pub projects: Option<Vec<serde_json::Value>>,
}

/// `POST /api/0/organizations/{org}/artifactbundle/assemble/`
///
/// Assembles previously uploaded chunks into an artifact bundle (ZIP),
/// extracts sourcemaps by debug ID, and stores them.
pub async fn assemble(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AssembleRequest>,
) -> Result<impl IntoResponse, super::ApiError> {
    let key_project_id = super::validate_api_key(&state.pool, &headers, "sourcemap").await?;

    let project_id = match resolve_project_id(&body.projects) {
        0 => key_project_id,
        id if id == key_project_id => id,
        _ => {
            return Err(super::ApiError::new(
                StatusCode::FORBIDDEN,
                "API key not valid for this project",
            ))
        }
    };

    // Chunk checksums must be 40-char hex SHA1.
    if body.chunks.len() > 128 {
        return Err(super::ApiError::new(
            StatusCode::BAD_REQUEST,
            "too many chunks",
        ));
    }
    for checksum in &body.chunks {
        if checksum.len() != 40 || !checksum.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(super::ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid chunk checksum",
            ));
        }
    }

    if let Some(answer) = missing_chunks(&state.sourcemap_pool, &body.chunks, project_id).await? {
        return Ok(answer);
    }

    // An assembled bundle can take about 1 GiB; the task owns the permit so a cancelled request can't free it early.
    let permit = ASSEMBLE
        .acquire()
        .await
        .map_err(super::ApiError::internal)?;
    let pool = state.sourcemap_pool.clone();
    tokio::spawn(async move {
        let _permit = permit;
        store_bundle(&pool, body, project_id).await
    })
    .await
    .map_err(super::ApiError::internal)?
}

/// Answers with the missing chunks so sentry-cli uploads them before retrying assemble.
async fn missing_chunks(
    pool: &DbPool,
    chunks: &[String],
    project_id: u64,
) -> Result<Option<Json<serde_json::Value>>, super::ApiError> {
    let missing = sourcemap::find_missing_chunks(pool, chunks, project_id)
        .await
        .map_err(|e| {
            tracing::error!("check missing chunks: {e}");
            super::ApiError::internal(e)
        })?;
    Ok((!missing.is_empty()).then(|| {
        Json(json!({
            "state": "not_found",
            "missingChunks": missing,
        }))
    }))
}

async fn store_bundle(
    pool: &DbPool,
    body: AssembleRequest,
    project_id: u64,
) -> Result<Json<serde_json::Value>, super::ApiError> {
    // Again under the permit: another assemble of the same bundle deletes its chunks.
    if let Some(answer) = missing_chunks(pool, &body.chunks, project_id).await? {
        return Ok(answer);
    }

    let zip_data = sourcemap::assemble_chunks(pool, &body.chunks, project_id)
        .await
        .map_err(|e| {
            if e.downcast_ref::<sourcemap::BundleTooLarge>().is_some() {
                super::ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, e.to_string())
            } else {
                tracing::error!("assemble chunks: {e}");
                super::ApiError::internal(e)
            }
        })?;

    let entries = sourcemap::parse_artifact_bundle(zip_data, body.checksum)
        .await
        .map_err(|e| {
            if e.downcast_ref::<sourcemap::ChecksumMismatch>().is_some() {
                super::ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
            } else if e.downcast_ref::<sourcemap::BadBundle>().is_some() {
                tracing::warn!("assemble: {e}");
                super::ApiError::new(StatusCode::BAD_REQUEST, "invalid artifact bundle")
            } else {
                tracing::error!("parse artifact bundle: {e}");
                super::ApiError::internal(e)
            }
        })?;

    // Chunks are kept on failure so sentry-cli can retry the assemble.
    for entry in &entries {
        sourcemap::store_sourcemap(pool, entry, project_id)
            .await
            .map_err(|e| {
                super::ApiError::internal(format_args!("store sourcemap {}: {e}", entry.debug_id))
            })?;
    }

    if let Err(e) = sourcemap::delete_chunks(pool, &body.chunks, project_id).await {
        tracing::warn!("cleanup chunks: {e}");
    }

    tracing::info!("stored {} sourcemaps from artifact bundle", entries.len());
    Ok(Json(json!({
        "state": "ok",
        "missingChunks": []
    })))
}

fn resolve_project_id(projects: &Option<Vec<serde_json::Value>>) -> u64 {
    projects
        .as_ref()
        .and_then(|p| p.first())
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0)
}

#[cfg(all(test, feature = "sqlite", not(feature = "postgres")))]
mod tests {
    use std::io::Write;

    use axum::http::HeaderValue;

    use super::*;

    const TOKEN: &str = "sk_test_sourcemap_token";

    fn bundle() -> Vec<u8> {
        let debug_id = "f3a1b2c4-1111-2222-3333-444455556666";
        let manifest = json!({
            "files": {
                "app.js.map": { "type": "source_map", "url": "~/app.js.map", "debug_id": debug_id }
            }
        });
        let map = json!({
            "version": 3, "sources": ["app.js"], "names": [], "mappings": "", "debug_id": debug_id
        });
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(manifest.to_string().as_bytes()).unwrap();
        zip.start_file("app.js.map", opts).unwrap();
        zip.write_all(map.to_string().as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    // `ASSEMBLE` is shared by the whole test binary.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn setup() -> (AppState, String, tokio::sync::MutexGuard<'static, ()>) {
        let serial = SERIAL.lock().await;
        let pool = crate::db::open_test_pool().await;
        sqlx::query("INSERT INTO projects (project_id, source) VALUES (1, 'manual')")
            .execute(&pool)
            .await
            .unwrap();
        let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(TOKEN.as_bytes()));
        crate::queries::api_keys::create_api_key(&pool, 1, "sourcemap", &hash, "sk_test")
            .await
            .unwrap();
        let zip = bundle();
        let checksum = sourcemap::sha1_hex(&zip);
        sourcemap::store_chunk(&pool, &checksum, &zip, 1)
            .await
            .unwrap();
        let (state, _channels) = AppState::for_test(pool);
        (state, checksum, serial)
    }

    async fn call_assemble(state: &AppState, checksum: &str) -> axum::response::Response {
        call_assemble_with(state, checksum, checksum).await
    }

    async fn call_assemble_with(
        state: &AppState,
        bundle_checksum: &str,
        chunk: &str,
    ) -> axum::response::Response {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
        );
        let body = AssembleRequest {
            checksum: Some(bundle_checksum.to_string()),
            chunks: vec![chunk.to_string()],
            projects: None,
        };
        match assemble(State(state.clone()), headers, Json(body)).await {
            Ok(r) => r.into_response(),
            Err(e) => e.into_response(),
        }
    }

    async fn count(pool: &DbPool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn assemble_stores_sourcemaps_and_deletes_chunks() {
        let (state, checksum, _serial) = setup().await;
        let resp = call_assemble(&state, &checksum).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM sourcemaps").await,
            1
        );
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM upload_chunks").await,
            0
        );
    }

    #[tokio::test]
    async fn assemble_keeps_chunks_when_a_store_fails() {
        let (state, checksum, _serial) = setup().await;
        sqlx::query("DROP TABLE sourcemaps")
            .execute(&state.pool)
            .await
            .unwrap();
        let resp = call_assemble(&state, &checksum).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM upload_chunks").await,
            1
        );
    }

    async fn body_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn assemble_checksum_mismatch_is_400() {
        let (state, checksum, _serial) = setup().await;
        let wrong = "0".repeat(40);
        let resp = call_assemble_with(&state, &wrong, &checksum).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(resp).await,
            json!({ "detail": "bundle checksum mismatch" })
        );
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM sourcemaps").await,
            0
        );
    }

    #[tokio::test]
    async fn assemble_non_zip_bundle_is_400() {
        let (state, _, _serial) = setup().await;
        let data = b"not a zip archive";
        let checksum = sourcemap::sha1_hex(data);
        sourcemap::store_chunk(&state.sourcemap_pool, &checksum, data, 1)
            .await
            .unwrap();
        let resp = call_assemble(&state, &checksum).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM upload_chunks").await,
            2
        );
    }

    #[tokio::test]
    async fn second_assemble_waits_for_the_first() {
        let (state, checksum, _serial) = setup().await;
        let permit = ASSEMBLE.acquire().await.unwrap();
        let mut call = std::pin::pin!(call_assemble(&state, &checksum));
        let waited =
            tokio::time::timeout(std::time::Duration::from_millis(150), call.as_mut()).await;
        assert!(waited.is_err(), "assemble ran while the permit was held");
        drop(permit);
        assert_eq!(call.await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn aborted_assemble_finishes_and_keeps_its_permit() {
        const SETTLE: std::time::Duration = std::time::Duration::from_millis(50);
        let (state, checksum, _serial) = setup().await;
        let permit = ASSEMBLE.acquire().await.unwrap();
        let call = tokio::spawn({
            let state = state.clone();
            async move { call_assemble(&state, &checksum).await }
        });
        tokio::time::sleep(SETTLE).await;
        let conn = state.sourcemap_pool.acquire().await.unwrap();
        drop(permit);
        tokio::time::sleep(SETTLE).await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(
            ASSEMBLE.try_acquire().is_err(),
            "the aborted assemble gave its permit back"
        );

        drop(conn);
        let _finished = ASSEMBLE.acquire().await.unwrap();
        assert_eq!(
            count(&state.pool, "SELECT COUNT(*) FROM sourcemaps").await,
            1
        );
    }

    #[tokio::test]
    async fn missing_chunks_are_answered_without_waiting() {
        let (state, _, _serial) = setup().await;
        let _permit = ASSEMBLE.acquire().await.unwrap();
        let unknown = "0".repeat(40);
        let resp = call_assemble(&state, &unknown).await;
        assert_eq!(body_json(resp).await["state"], "not_found");
    }

    #[tokio::test]
    async fn assemble_queued_behind_the_same_bundle_asks_for_the_chunks() {
        let (state, checksum, _serial) = setup().await;
        let permit = ASSEMBLE.acquire().await.unwrap();
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(permit);
        };
        let (first, second, ()) = tokio::join!(
            call_assemble(&state, &checksum),
            call_assemble(&state, &checksum),
            release
        );
        assert_eq!(body_json(first).await["state"], "ok");
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(
            body_json(second).await,
            json!({ "state": "not_found", "missingChunks": [checksum] })
        );
    }

    #[tokio::test]
    async fn stored_sourcemap_round_trips_through_decode() {
        let (state, checksum, _serial) = setup().await;
        let resp = call_assemble(&state, &checksum).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let data: Vec<u8> = sqlx::query_scalar("SELECT data FROM sourcemaps")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        let sm = sourcemap::decode_sourcemap(&data).unwrap();
        assert_eq!(sm.get_source(0), Some("app.js"));
    }
}
