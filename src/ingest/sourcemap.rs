//! Sourcemap storage and resolution. Handles artifact bundle parsing
//! (ZIP files from `sentry-cli sourcemaps upload`) and on-the-fly
//! stack frame resolution using debug IDs.

use anyhow::{Context, Result};
use std::io::Read;

// Bundle parsing limits (ZIP directory is attacker-controlled)

const MAX_BUNDLE_ENTRIES: usize = 10_000;
const MAX_BUNDLE_ENTRY_BYTES: usize = 64 * 1024 * 1024; // 64 MiB per entry
pub const MAX_BUNDLE_TOTAL_BYTES: usize = 512 * 1024 * 1024; // 512 MiB total, zip-bomb guard

/// Decoded sourcemap bytes loaded to render one event. Parsed maps are larger.
const MAX_RENDER_DECODED_BYTES: usize = 128 * 1024 * 1024;

/// Distinct debug ids resolved for a single event. `debug_meta.images` is
/// attacker-controlled; a real bundled app stays well under this.
pub const MAX_EVENT_DEBUG_IDS: usize = 512;

const MIN_DEBUG_ID_LEN: usize = 8;
const MAX_DEBUG_ID_LEN: usize = 64;

/// Length sanity check only: debug id formats differ per platform.
pub fn is_plausible_debug_id(id: &str) -> bool {
    (MIN_DEBUG_ID_LEN..=MAX_DEBUG_ID_LEN).contains(&id.len())
}

/// Assembling persisted chunks exceeded the bundle size cap.
#[derive(Debug)]
pub struct BundleTooLarge {
    pub size: usize,
    pub limit: usize,
}

impl std::fmt::Display for BundleTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "assembled bundle exceeds size limit ({} > {} bytes)",
            self.size, self.limit
        )
    }
}

impl std::error::Error for BundleTooLarge {}

/// The assembled bundle does not hash to the checksum the client sent.
#[derive(Debug)]
pub struct ChecksumMismatch;

impl std::fmt::Display for ChecksumMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bundle checksum mismatch")
    }
}

impl std::error::Error for ChecksumMismatch {}

/// The assembled bundle could not be parsed.
#[derive(Debug)]
pub struct BadBundle(pub String);

impl std::fmt::Display for BadBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid artifact bundle: {}", self.0)
    }
}

impl std::error::Error for BadBundle {}

pub fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    hex::encode(sha1::Sha1::digest(data))
}

// Types

pub struct SourcemapEntry {
    pub debug_id: String,
    pub source_url: Option<String>,
    pub data: Vec<u8>,
}

pub struct ResolvedFrame {
    pub filename: String,
    pub function: Option<String>,
    pub lineno: u32,
    pub colno: u32,
    pub context_line: Option<String>,
    pub pre_context: Vec<String>,
    pub post_context: Vec<String>,
}

// Artifact bundle parsing

/// Verify and parse a sourcemap bundle (ZIP) on a blocking task. Fails with
/// [`ChecksumMismatch`] or [`BadBundle`] for client errors.
pub async fn parse_artifact_bundle(
    zip_data: Vec<u8>,
    expected_sha1: Option<String>,
) -> Result<Vec<SourcemapEntry>> {
    tokio::task::spawn_blocking(move || {
        if expected_sha1.is_some_and(|expected| sha1_hex(&zip_data) != expected) {
            return Err(ChecksumMismatch.into());
        }
        parse_artifact_bundle_sync(&zip_data).map_err(|e| BadBundle(format!("{e:#}")).into())
    })
    .await
    .context("sourcemap bundle parse task join failed")?
}

pub fn parse_artifact_bundle_sync(zip_data: &[u8]) -> Result<Vec<SourcemapEntry>> {
    parse_bundle_capped(zip_data, MAX_BUNDLE_ENTRY_BYTES, MAX_BUNDLE_TOTAL_BYTES)
}

fn parse_bundle_capped(
    zip_data: &[u8],
    max_entry: usize,
    max_total: usize,
) -> Result<Vec<SourcemapEntry>> {
    let cursor = std::io::Cursor::new(zip_data);
    let mut archive = zip::ZipArchive::new(cursor).context("invalid ZIP archive")?;

    if archive.len() > MAX_BUNDLE_ENTRIES {
        anyhow::bail!(
            "bundle exceeds entry count limit ({} > {MAX_BUNDLE_ENTRIES})",
            archive.len()
        );
    }

    let mut total: usize = 0;
    // Manifest may be at the root or under artifact-bundle/.
    let manifest = try_read_manifest(&mut archive, max_entry, max_total, &mut total)?;

    let mut entries = Vec::new();

    if let Some(files) = manifest.get("files").and_then(|f| f.as_object()) {
        for (zip_path, meta) in files {
            let file_type = meta.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if file_type != "source_map" && file_type != "sourcemap" {
                continue;
            }

            let debug_id = extract_debug_id(meta);
            let debug_id = match debug_id {
                Some(id) => id,
                None => continue,
            };

            let source_url = meta
                .get("url")
                .or_else(|| meta.get("abs_path"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let read = read_zip_entry(&mut archive, zip_path, max_entry, &mut total);
            check_total(total, max_total)?;
            let data = match read {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("skipping {zip_path:?}: {e}");
                    continue;
                }
            };

            entries.push(SourcemapEntry {
                debug_id,
                source_url,
                data,
            });
        }
    }

    // Fallback when no manifest entries: scan .map files for embedded debug_id.
    if entries.is_empty() {
        entries = scan_for_sourcemaps(&mut archive, max_entry, max_total, &mut total)?;
    }

    Ok(entries)
}

fn try_read_manifest(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    max_entry: usize,
    max_total: usize,
    total: &mut usize,
) -> Result<serde_json::Value> {
    for name in &["manifest.json", "artifact-bundle/manifest.json"] {
        let read = read_zip_entry(archive, name, max_entry, total);
        check_total(*total, max_total)?;
        if let Ok(data) = read {
            if let Ok(val) = serde_json::from_slice(&data) {
                return Ok(val);
            }
        }
    }
    Ok(serde_json::Value::Object(serde_json::Map::new()))
}

fn extract_debug_id(meta: &serde_json::Value) -> Option<String> {
    if let Some(id) = meta
        .get("headers")
        .and_then(|h| h.get("debug-id"))
        .and_then(|v| v.as_str())
    {
        return Some(normalize_debug_id(id));
    }
    if let Some(id) = meta
        .get("debug_id")
        .or_else(|| meta.get("debugId"))
        .and_then(|v| v.as_str())
    {
        return Some(normalize_debug_id(id));
    }
    None
}

/// Normalize debug IDs; strips the optional `-sourcemap` suffix.
fn normalize_debug_id(id: &str) -> String {
    id.split_once("-sourcemap")
        .map(|(base, _)| base.to_string())
        .unwrap_or_else(|| id.to_string())
        .to_lowercase()
}

fn check_total(total: usize, max_total: usize) -> Result<()> {
    if total > max_total {
        anyhow::bail!("bundle exceeds total decompressed size limit ({total} > {max_total})");
    }
    Ok(())
}

/// Adds the decompressed bytes to `total` even when the read fails, so callers check it before the result.
fn read_zip_entry(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    name: &str,
    max_entry: usize,
    total: &mut usize,
) -> Result<Vec<u8>> {
    let file = archive.by_name(name)?;
    // `file.size()` is attacker-controlled; `Read::take` bounds the decompressed read against zip bombs.
    let cap = file.size().min(max_entry as u64) as usize;
    let mut buf = Vec::with_capacity(cap);
    let read = file.take(max_entry as u64 + 1).read_to_end(&mut buf);
    *total = total.saturating_add(buf.len());
    read?;
    if buf.len() > max_entry {
        anyhow::bail!(
            "bundle entry {name:?} exceeds size limit ({} > {max_entry})",
            buf.len()
        );
    }
    Ok(buf)
}

/// Fallback: scan all .map files in the archive for embedded debug_id
fn scan_for_sourcemaps(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    max_entry: usize,
    max_total: usize,
    total: &mut usize,
) -> Result<Vec<SourcemapEntry>> {
    let mut entries = Vec::new();
    let names: Vec<String> = (0..archive.len())
        .filter_map(|i| {
            let file = archive.by_index(i).ok()?;
            file.name().ok().map(|n| n.into_owned())
        })
        .collect();

    for name in &names {
        if !name.ends_with(".map") {
            continue;
        }
        let read = read_zip_entry(archive, name, max_entry, total);
        check_total(*total, max_total)?;
        let Ok(data) = read else { continue };

        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&data) {
            let debug_id = val
                .get("debug_id")
                .or_else(|| val.get("debugId"))
                .and_then(|v| v.as_str())
                .map(normalize_debug_id);

            if let Some(id) = debug_id {
                entries.push(SourcemapEntry {
                    debug_id: id,
                    source_url: Some(name.clone()),
                    data,
                });
            }
        }
    }

    Ok(entries)
}

// Frame resolution

/// Context lines to show above/below the error line
const CONTEXT_LINES: u32 = 5;

/// Resolve a minified stack frame using a parsed sourcemap.
pub fn resolve_frame(sm: &sourcemap::SourceMap, line: u32, col: u32) -> Option<ResolvedFrame> {
    // sourcemap crate uses 0-indexed line/col
    let token = sm.lookup_token(line.saturating_sub(1), col.saturating_sub(1))?;

    let src_id = token.get_src_id();
    let orig_line = token.get_src_line(); // 0-indexed
    let orig_col = token.get_src_col();

    let filename = token.get_source().unwrap_or("<unknown>").to_string();
    let function = token.get_name().map(|s| s.to_string());

    let (context_line, pre_context, post_context) = if let Some(source) = sm.get_source_view(src_id)
    {
        extract_context(source, orig_line)
    } else {
        (None, Vec::new(), Vec::new())
    };

    Some(ResolvedFrame {
        filename,
        function,
        lineno: orig_line + 1, // back to 1-indexed
        colno: orig_col + 1,
        context_line,
        pre_context,
        post_context,
    })
}

fn extract_context(
    source: &sourcemap::SourceView,
    line_idx: u32,
) -> (Option<String>, Vec<String>, Vec<String>) {
    // `get_line` reports an empty extra line after a final newline.
    let line_at = |i: u32| {
        source
            .get_line(i)
            .filter(|l| !l.is_empty() || source.get_line(i.saturating_add(1)).is_some())
    };
    let Some(line) = line_at(line_idx) else {
        return (None, Vec::new(), Vec::new());
    };
    let lines = |range: std::ops::Range<u32>| -> Vec<String> {
        range.map_while(line_at).map(str::to_string).collect()
    };
    let next = line_idx.saturating_add(1);

    (
        Some(line.to_string()),
        lines(line_idx.saturating_sub(CONTEXT_LINES)..line_idx),
        lines(next..next.saturating_add(CONTEXT_LINES)),
    )
}

// DB helpers

use crate::db::{sql, DbPool};
use sqlx::Row;

/// Store a sourcemap entry (zstd-compressed) in the database.
pub async fn store_sourcemap(pool: &DbPool, entry: &SourcemapEntry, project_id: u64) -> Result<()> {
    let compressed =
        zstd::encode_all(entry.data.as_slice(), 3).context("zstd compress sourcemap")?;

    sqlx::query(sql!(
        "INSERT INTO sourcemaps (debug_id, source_url, data, project_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (project_id, debug_id) DO UPDATE SET
             data = excluded.data,
             source_url = excluded.source_url,
             created_at = excluded.created_at"
    ))
    .bind(&entry.debug_id)
    .bind(entry.source_url.as_deref())
    .bind(&compressed)
    .bind(project_id as i64)
    .execute(pool)
    .await?;

    Ok(())
}

/// Store a chunk for later assembly.
pub async fn store_chunk(
    pool: &DbPool,
    checksum: &str,
    data: &[u8],
    project_id: u64,
) -> Result<()> {
    sqlx::query(sql!(
        "INSERT INTO upload_chunks (checksum, project_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT (checksum, project_id) DO NOTHING"
    ))
    .bind(checksum)
    .bind(project_id as i64)
    .bind(data)
    .execute(pool)
    .await?;

    Ok(())
}

/// Return the subset of `checksums` that are not yet stored.
pub async fn find_missing_chunks(
    pool: &DbPool,
    checksums: &[String],
    project_id: u64,
) -> Result<Vec<String>> {
    if checksums.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders: Vec<String> = (1..=checksums.len()).map(|i| format!("?{i}")).collect();
    let pid_idx = checksums.len() + 1;
    let query = format!(
        "SELECT checksum FROM upload_chunks WHERE project_id = ?{pid_idx} AND checksum IN ({})",
        placeholders.join(", ")
    );
    let mut q = sqlx::query_scalar::<_, String>(crate::db::dyn_sql(&query));
    for cs in checksums {
        q = q.bind(cs.clone());
    }
    q = q.bind(project_id as i64);

    let found: Vec<String> = q.fetch_all(pool).await?;
    let found_set: std::collections::HashSet<&str> = found.iter().map(|s| s.as_str()).collect();
    Ok(checksums
        .iter()
        .filter(|cs| !found_set.contains(cs.as_str()))
        .cloned()
        .collect())
}

/// Read chunks in order and concatenate them into a single buffer,
/// capped at [`MAX_BUNDLE_TOTAL_BYTES`].
pub async fn assemble_chunks(
    pool: &DbPool,
    checksums: &[String],
    project_id: u64,
) -> Result<Vec<u8>> {
    assemble_chunks_capped(pool, checksums, project_id, MAX_BUNDLE_TOTAL_BYTES).await
}

// Per-request upload caps don't bound the total of persisted chunks, so the
// cumulative size must be checked here before the buffer grows.
async fn assemble_chunks_capped(
    pool: &DbPool,
    checksums: &[String],
    project_id: u64,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut result = Vec::new();
    for checksum in checksums {
        let row = sqlx::query(sql!(
            "SELECT data FROM upload_chunks WHERE checksum = ?1 AND project_id = ?2"
        ))
        .bind(checksum)
        .bind(project_id as i64)
        .fetch_optional(pool)
        .await?;

        match row {
            Some(row) => {
                let data: Vec<u8> = row.get("data");
                let size = result.len().saturating_add(data.len());
                if size > max_bytes {
                    return Err(BundleTooLarge {
                        size,
                        limit: max_bytes,
                    }
                    .into());
                }
                result.extend_from_slice(&data);
            }
            None => anyhow::bail!("missing chunk: {checksum}"),
        }
    }
    Ok(result)
}

/// Delete chunks after successful assembly.
pub async fn delete_chunks(pool: &DbPool, checksums: &[String], project_id: u64) -> Result<()> {
    for checksum in checksums {
        sqlx::query(sql!(
            "DELETE FROM upload_chunks WHERE checksum = ?1 AND project_id = ?2"
        ))
        .bind(checksum)
        .bind(project_id as i64)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Load and decompress a sourcemap by debug_id (scoped to project_id), then parse it.
pub async fn load_sourcemap(
    pool: &DbPool,
    debug_id: &str,
    project_id: u64,
) -> Result<Option<sourcemap::SourceMap>> {
    let row = sqlx::query(sql!(
        "SELECT data FROM sourcemaps WHERE debug_id = ?1 AND project_id = ?2"
    ))
    .bind(debug_id)
    .bind(project_id as i64)
    .fetch_optional(pool)
    .await?;

    let row = match row {
        Some(r) => r,
        None => return Ok(None),
    };

    let compressed: Vec<u8> = row.get("data");
    let sm = tokio::task::spawn_blocking(move || decode_sourcemap(&compressed))
        .await
        .context("sourcemap decode task join failed")??;

    Ok(Some(sm))
}

/// Load and parse sourcemaps for one render (scoped to `project_id`), within
/// [`MAX_RENDER_DECODED_BYTES`]. Missing, unparseable or over-budget ids are
/// absent from the returned map.
pub async fn load_sourcemaps(
    pool: &DbPool,
    debug_ids: &[String],
    project_id: u64,
) -> Result<std::collections::HashMap<String, sourcemap::SourceMap>> {
    load_sourcemaps_within(pool, debug_ids, project_id, MAX_RENDER_DECODED_BYTES).await
}

/// `debug_ids` are in priority order; earlier ids get the budget first.
async fn load_sourcemaps_within(
    pool: &DbPool,
    debug_ids: &[String],
    project_id: u64,
    budget: usize,
) -> Result<std::collections::HashMap<String, sourcemap::SourceMap>> {
    let mut maps = std::collections::HashMap::new();
    let mut remaining = budget;

    // One query per map: a batched read would pull compressed blobs ahead of the budget check.
    for debug_id in debug_ids {
        if remaining == 0 {
            break;
        }
        let row = sqlx::query(sql!(
            "SELECT data FROM sourcemaps WHERE debug_id = ?1 AND project_id = ?2"
        ))
        .bind(debug_id)
        .bind(project_id as i64)
        .fetch_optional(pool)
        .await?;
        let Some(row) = row else { continue };

        let compressed: Vec<u8> = row.get("data");
        let limit = remaining.min(MAX_BUNDLE_ENTRY_BYTES);
        let decoded = tokio::task::spawn_blocking(move || {
            decode_capped(&compressed, limit)
                .map(|raw| (raw.len(), sourcemap::SourceMap::from_slice(&raw)))
        })
        .await
        .context("sourcemap decode task join failed")?;

        match decoded {
            Ok((len, Ok(sm))) => {
                remaining -= len;
                maps.insert(debug_id.clone(), sm);
            }
            Ok((len, Err(e))) => {
                remaining -= len;
                tracing::warn!("skipping sourcemap {debug_id}: parse sourcemap: {e}");
            }
            Err(e) => tracing::warn!("skipping sourcemap {debug_id}: {e:#}"),
        }
    }
    Ok(maps)
}

pub fn decode_sourcemap(compressed: &[u8]) -> Result<sourcemap::SourceMap> {
    let raw = decode_capped(compressed, MAX_BUNDLE_ENTRY_BYTES)?;
    sourcemap::SourceMap::from_slice(&raw).context("parse sourcemap")
}

/// zstd-decode `compressed`, failing once the output exceeds `limit` bytes.
fn decode_capped(compressed: &[u8], limit: usize) -> Result<Vec<u8>> {
    let decoder =
        zstd::stream::read::Decoder::new(compressed).context("zstd decompress sourcemap")?;
    let mut buf = Vec::new();
    decoder
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .context("zstd decompress sourcemap")?;
    if buf.len() > limit {
        anyhow::bail!("decoded sourcemap exceeds size limit (> {limit} bytes)");
    }
    Ok(buf)
}

/// Delete sourcemaps older than `max_age_secs`. Tied to the same retention
/// window as events so old debug artifacts don't accumulate forever.
pub async fn cleanup_old_sourcemaps(pool: &DbPool, max_age_secs: i64) -> Result<u64> {
    let cutoff = chrono::Utc::now().timestamp() - max_age_secs;
    let result = sqlx::query(sql!("DELETE FROM sourcemaps WHERE created_at < ?1"))
        .bind(cutoff)
        .execute(pool)
        .await?;

    Ok(result.rows_affected())
}

/// Delete old upload chunks (stale uploads that were never assembled).
pub async fn cleanup_stale_chunks(pool: &DbPool, max_age_secs: i64) -> Result<u64> {
    let cutoff = chrono::Utc::now().timestamp() - max_age_secs;
    let result = sqlx::query(sql!("DELETE FROM upload_chunks WHERE created_at < ?1"))
        .bind(cutoff)
        .execute(pool)
        .await?;

    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_test_pool;

    fn map_with_source(source: &str) -> Vec<u8> {
        format!(
            r#"{{"version":3,"sources":["{source}"],"names":[],"mappings":"AAAA","sourcesContent":["x"]}}"#
        )
        .into_bytes()
    }

    fn entry(debug_id: &str, source: &str) -> SourcemapEntry {
        SourcemapEntry {
            debug_id: debug_id.to_string(),
            source_url: None,
            data: map_with_source(source),
        }
    }

    #[test]
    fn resolved_frame_carries_the_surrounding_source_lines() {
        // "AAMA" maps generated 0:0 to line 6 of the first source.
        let resolve = |line_count: usize, end: &str| {
            let source: Vec<_> = (0..line_count).map(|i| format!("l{i}")).collect();
            let map = serde_json::json!({
                "version": 3, "sources": ["a.ts"], "names": [], "mappings": "AAMA",
                "sourcesContent": [source.join("\n") + end],
            });
            let sm = sourcemap::SourceMap::from_slice(map.to_string().as_bytes()).unwrap();
            resolve_frame(&sm, 1, 1).unwrap()
        };

        let frame = resolve(20, "");
        assert_eq!(frame.lineno, 7);
        assert_eq!(frame.pre_context, ["l1", "l2", "l3", "l4", "l5"]);
        assert_eq!(frame.context_line.as_deref(), Some("l6"));
        assert_eq!(frame.post_context, ["l7", "l8", "l9", "l10", "l11"]);

        for end in ["", "\n"] {
            assert_eq!(resolve(8, end).post_context, ["l7"]);
        }
        assert_eq!(resolve(8, "\n\nx").post_context, ["l7", "", "x"]);

        let past_the_end = resolve(3, "");
        assert_eq!(past_the_end.context_line, None);
        assert!(past_the_end.pre_context.is_empty());
    }

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in files {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn failed_entries_count_toward_the_total() {
        const MAX_ENTRY: usize = 512;
        let assert_total = |zip: &[u8], total: usize| {
            assert!(parse_bundle_capped(zip, MAX_ENTRY, total).is_ok());
            assert!(parse_bundle_capped(zip, MAX_ENTRY, total - 1).is_err());
        };
        let oversized = [b'x'; 2 * MAX_ENTRY];

        // Not named `.map`, so the fallback scan leaves them alone.
        let manifest = serde_json::json!({ "files": {
            "a": { "type": "source_map", "debug_id": "aaaaaaaa1111" },
            "b": { "type": "source_map", "debug_id": "bbbbbbbb2222" },
        } })
        .to_string();
        let listed = zip_of(&[
            ("manifest.json", manifest.as_bytes()),
            ("a", &oversized),
            ("b", &oversized),
        ]);
        assert_total(&listed, manifest.len() + 2 * (MAX_ENTRY + 1));

        let scanned = zip_of(&[("a.map", &oversized), ("b.map", &oversized)]);
        assert_total(&scanned, 2 * (MAX_ENTRY + 1));

        let mut corrupt = zip_of(&[("a.map", b"checksummed")]);
        let at = corrupt.windows(11).position(|w| w == b"checksummed");
        corrupt[at.unwrap()] ^= 1;
        assert_total(&corrupt, 11);
    }

    #[tokio::test]
    async fn reuploaded_sourcemap_gets_a_new_age() {
        let pool = open_test_pool().await;
        let map = entry("aaaaaaaa1111", "a.js");
        store_sourcemap(&pool, &map, 1).await.unwrap();
        sqlx::query(sql!("UPDATE sourcemaps SET created_at = 1000"))
            .execute(&pool)
            .await
            .unwrap();

        store_sourcemap(&pool, &map, 1).await.unwrap();
        assert_eq!(cleanup_old_sourcemaps(&pool, 3600).await.unwrap(), 0);
        assert!(load_sourcemap(&pool, "aaaaaaaa1111", 1)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn assemble_chunks_within_cap_concatenates() {
        let pool = open_test_pool().await;
        store_chunk(&pool, "aaaa", b"hello", 1).await.unwrap();
        store_chunk(&pool, "bbbb", b"world", 1).await.unwrap();

        let checksums = vec!["aaaa".to_string(), "bbbb".to_string()];
        let data = assemble_chunks_capped(&pool, &checksums, 1, 10)
            .await
            .unwrap();
        assert_eq!(data, b"helloworld");
    }

    #[tokio::test]
    async fn assemble_chunks_rejects_total_over_cap() {
        let pool = open_test_pool().await;
        store_chunk(&pool, "aaaa", b"hello", 1).await.unwrap();
        store_chunk(&pool, "bbbb", b"world", 1).await.unwrap();

        let checksums = vec!["aaaa".to_string(), "bbbb".to_string()];
        let err = assemble_chunks_capped(&pool, &checksums, 1, 9)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<BundleTooLarge>().is_some());
    }

    #[tokio::test]
    async fn assemble_chunks_counts_repeated_checksums() {
        let pool = open_test_pool().await;
        store_chunk(&pool, "aaaa", b"hello", 1).await.unwrap();

        let checksums = vec!["aaaa".to_string(); 3];
        let err = assemble_chunks_capped(&pool, &checksums, 1, 12)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<BundleTooLarge>().is_some());
    }

    #[tokio::test]
    async fn load_is_scoped_by_project() {
        let pool = open_test_pool().await;
        store_sourcemap(&pool, &entry("dead", "a.js"), 1)
            .await
            .unwrap();

        assert!(load_sourcemap(&pool, "dead", 1).await.unwrap().is_some());
        assert!(load_sourcemap(&pool, "dead", 2).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn batch_load_returns_found_ids_scoped_by_project() {
        let pool = open_test_pool().await;
        store_sourcemap(&pool, &entry("aaaaaaaa1111", "a.js"), 1)
            .await
            .unwrap();
        store_sourcemap(&pool, &entry("bbbbbbbb2222", "b.js"), 1)
            .await
            .unwrap();
        store_sourcemap(&pool, &entry("cccccccc3333", "c.js"), 2)
            .await
            .unwrap();

        let ids = vec![
            "aaaaaaaa1111".to_string(),
            "bbbbbbbb2222".to_string(),
            "cccccccc3333".to_string(),
            "missing00000".to_string(),
        ];
        let map = load_sourcemaps(&pool, &ids, 1).await.unwrap();

        assert_eq!(map.len(), 2);
        assert_eq!(map["aaaaaaaa1111"].get_source(0), Some("a.js"));
        assert_eq!(map["bbbbbbbb2222"].get_source(0), Some("b.js"));
    }

    #[tokio::test]
    async fn batch_load_empty_ids_skips_query() {
        let pool = open_test_pool().await;
        assert!(load_sourcemaps(&pool, &[], 1).await.unwrap().is_empty());
    }

    #[test]
    fn decode_capped_rejects_output_past_the_limit() {
        let raw = vec![b'x'; 4096];
        let compressed = zstd::encode_all(raw.as_slice(), 3).unwrap();
        assert_eq!(decode_capped(&compressed, 4096).unwrap(), raw);
        assert!(decode_capped(&compressed, 4095).is_err());
    }

    /// Stores a map for `source` and returns its decoded size.
    async fn store_map(pool: &DbPool, debug_id: &str, source: &str, padding: usize) -> usize {
        let data = format!(
            r#"{{"version":3,"sources":["{source}"],"names":[],"mappings":"AAAA","sourcesContent":["{}"]}}"#,
            "x".repeat(padding)
        )
        .into_bytes();
        let len = data.len();
        let entry = SourcemapEntry {
            debug_id: debug_id.into(),
            source_url: None,
            data,
        };
        store_sourcemap(pool, &entry, 1).await.unwrap();
        len
    }

    #[tokio::test]
    async fn render_budget_skips_maps_past_the_budget() {
        let pool = open_test_pool().await;
        let big = store_map(&pool, "aaaaaaaa1111", "big.ts", 4096).await;
        let small = store_map(&pool, "bbbbbbbb2222", "small.ts", 16).await;
        let broken = SourcemapEntry {
            debug_id: "cccccccc3333".into(),
            source_url: None,
            data: b"not a sourcemap".to_vec(),
        };
        store_sourcemap(&pool, &broken, 1).await.unwrap();
        assert!(small < big);

        let ids: Vec<String> = [
            "aaaaaaaa1111",
            "missing00000",
            "cccccccc3333",
            "bbbbbbbb2222",
        ]
        .map(String::from)
        .into();
        let budget = small + b"not a sourcemap".len();
        let maps = load_sourcemaps_within(&pool, &ids, 1, budget)
            .await
            .unwrap();
        assert_eq!(maps.keys().collect::<Vec<_>>(), vec!["bbbbbbbb2222"]);
        assert_eq!(maps["bbbbbbbb2222"].get_source(0), Some("small.ts"));

        // A parse failure still spends the decoded bytes.
        let maps = load_sourcemaps_within(&pool, &ids, 1, budget - 1)
            .await
            .unwrap();
        assert!(maps.is_empty());
    }

    #[tokio::test]
    async fn budget_goes_to_the_first_ids_in_order() {
        let pool = open_test_pool().await;
        let first = store_map(&pool, "aaaaaaaa1111", "a.ts", 64).await;
        let second = store_map(&pool, "bbbbbbbb2222", "b.ts", 64).await;
        assert_eq!(first, second);

        for order in [
            ["bbbbbbbb2222", "aaaaaaaa1111"],
            ["aaaaaaaa1111", "bbbbbbbb2222"],
        ] {
            let ids: Vec<String> = order.map(String::from).into();
            let maps = load_sourcemaps_within(&pool, &ids, 1, first).await.unwrap();
            assert_eq!(maps.keys().collect::<Vec<_>>(), vec![order[0]]);
        }
    }

    #[test]
    fn debug_id_shape_check_rejects_absurd_lengths() {
        assert!(is_plausible_debug_id("f3a1b2c4-1111-2222-3333-4444"));
        assert!(!is_plausible_debug_id("abc"));
        assert!(!is_plausible_debug_id(&"a".repeat(1024)));
    }

    #[tokio::test]
    async fn upsert_does_not_overwrite_other_project() {
        let pool = open_test_pool().await;
        store_sourcemap(&pool, &entry("beef", "a.js"), 1)
            .await
            .unwrap();
        store_sourcemap(&pool, &entry("beef", "b.js"), 2)
            .await
            .unwrap();

        let sm1 = load_sourcemap(&pool, "beef", 1).await.unwrap().unwrap();
        let sm2 = load_sourcemap(&pool, "beef", 2).await.unwrap().unwrap();
        assert_eq!(sm1.get_source(0), Some("a.js"));
        assert_eq!(sm2.get_source(0), Some("b.js"));
    }
}
