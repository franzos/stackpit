use anyhow::Result;
use sqlx::Row;

use crate::db::sql;
use crate::db::DbPool;

use super::types::{
    AttachmentInfo, EventDetail, EventNav, EventSupplements, ExtractedEventData, ProjectRepo,
    UserReportData,
};

/// Fetch all supplementary data for an event detail page (nav links,
/// attachments, user reports, commit SHA, repos) concurrently via `tokio::join!`.
pub async fn get_event_supplements(pool: &DbPool, event: &EventDetail) -> Result<EventSupplements> {
    let nav_fut = async {
        if let Some(fp) = event.fingerprint.as_deref() {
            or_warn(
                "adjacent events",
                &event.event_id,
                get_adjacent_events(pool, event.project_id, fp, event.timestamp, &event.event_id)
                    .await,
            )
        } else {
            EventNav::default()
        }
    };

    let attachments_fut = async {
        or_warn(
            "attachments",
            &event.event_id,
            list_attachments_for_event(pool, &event.event_id).await,
        )
    };

    let user_reports_fut = async {
        or_warn(
            "user reports",
            &event.event_id,
            list_user_reports_for_event(pool, event.project_id, &event.event_id).await,
        )
    };

    let commit_sha_fut = async {
        if let Some(version) = event.release.as_deref() {
            or_warn(
                "release",
                &event.event_id,
                super::releases::get_release(pool, event.project_id, version).await,
            )
            .and_then(|r| r.commit_sha)
        } else {
            None
        }
    };

    let repos_fut = async {
        or_warn(
            "project repos",
            &event.event_id,
            get_project_repos(pool, event.project_id).await,
        )
    };

    let (event_nav, attachments, user_reports, commit_sha, repos) = tokio::join!(
        nav_fut,
        attachments_fut,
        user_reports_fut,
        commit_sha_fut,
        repos_fut
    );

    Ok(EventSupplements {
        event_nav,
        attachments,
        user_reports,
        commit_sha,
        repos,
    })
}

fn or_warn<T: Default, E: std::fmt::Display>(
    what: &str,
    event_id: &str,
    result: Result<T, E>,
) -> T {
    result.unwrap_or_else(|e| {
        tracing::warn!(event_id, "event {what} query failed: {e}");
        T::default()
    })
}

pub(crate) const USER_REPORTS_SQL: &str =
    "SELECT payload, timestamp FROM events JOIN event_payloads USING (event_id) \
     WHERE item_type = 'user_report' AND parent_event_id = ?1 AND project_id = ?2 \
     ORDER BY timestamp DESC";

/// Pull user reports attached to a parent event, from the parent's project only.
pub async fn list_user_reports_for_event(
    pool: &DbPool,
    project_id: u64,
    parent_event_id: &str,
) -> Result<Vec<UserReportData>> {
    let rows = sqlx::query(crate::db::dyn_sql(USER_REPORTS_SQL))
        .bind(parent_event_id)
        .bind(project_id as i64)
        .fetch_all(pool)
        .await?;

    let mut reports = Vec::new();
    for row in &rows {
        let blob: Vec<u8> = row.get("payload");
        let timestamp: i64 = row.get("timestamp");

        let json: serde_json::Value = match super::events::decompress_payload(&blob) {
            Ok(v) => v,
            Err(_) => continue,
        };

        reports.push(UserReportData {
            name: json.get("name").and_then(|v| v.as_str()).map(String::from),
            email: json.get("email").and_then(|v| v.as_str()).map(String::from),
            comments: json
                .get("comments")
                .and_then(|v| v.as_str())
                .map(String::from),
            timestamp,
        });
    }
    Ok(reports)
}

/// The bare `timestamp` bounds give Postgres an index range; it can't derive one from the `OR`.
const ADJACENT_EVENTS_SQL: &str = "SELECT
        COALESCE((SELECT event_count FROM issues WHERE project_id = ?4 AND fingerprint = ?1), 0) AS total,
        (SELECT event_id FROM events WHERE project_id = ?4 AND fingerprint = ?1 AND timestamp >= ?2
         AND (timestamp > ?2 OR (timestamp = ?2 AND event_id < ?3))
         ORDER BY timestamp ASC, event_id DESC LIMIT 1) AS prev_event_id,
        (SELECT event_id FROM events WHERE project_id = ?4 AND fingerprint = ?1 AND timestamp <= ?2
         AND (timestamp < ?2 OR (timestamp = ?2 AND event_id > ?3))
         ORDER BY timestamp DESC, event_id ASC LIMIT 1) AS next_event_id";

/// Find the prev/next events for navigation within an issue.
/// `total` is the issue row's `event_count`, which can trail by one aggregation flush.
pub async fn get_adjacent_events(
    pool: &DbPool,
    project_id: u64,
    fingerprint: &str,
    timestamp: i64,
    event_id: &str,
) -> Result<EventNav> {
    let row = sqlx::query(crate::db::dyn_sql(ADJACENT_EVENTS_SQL))
        .bind(fingerprint)
        .bind(timestamp)
        .bind(event_id)
        .bind(project_id as i64)
        .fetch_one(pool)
        .await?;

    Ok(EventNav {
        prev_event_id: row.get("prev_event_id"),
        next_event_id: row.get("next_event_id"),
        total: row.get::<i64, _>("total") as u64,
    })
}

/// List attachment metadata for an event -- no blob data, just the essentials.
/// Unscoped: callers must have checked the event's project.
pub async fn list_attachments_for_event(
    pool: &DbPool,
    event_id: &str,
) -> Result<Vec<AttachmentInfo>> {
    let rows = sqlx::query(sql!(
        "SELECT id, filename, content_type, CAST(LENGTH(data) AS BIGINT) FROM attachments WHERE event_id = ?1 ORDER BY filename"
    ))
    .bind(event_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|row| AttachmentInfo {
            id: row.get("id"),
            filename: row.get("filename"),
            content_type: row.get("content_type"),
            size: usize::try_from(row.get::<i64, _>(3) as u64).unwrap_or(usize::MAX),
        })
        .collect())
}

/// Fetch the raw attachment blob, scoped through its event's `project_id` to block cross-project IDOR.
pub async fn get_attachment_data(
    pool: &DbPool,
    project_id: i64,
    event_id: &str,
    filename: &str,
) -> Result<Option<(Vec<u8>, Option<String>)>> {
    let row = sqlx::query(sql!(
        "SELECT a.data, a.content_type FROM attachments a \
         JOIN events e ON e.event_id = a.event_id \
         WHERE e.project_id = ?1 AND a.event_id = ?2 AND a.filename = ?3"
    ))
    .bind(project_id)
    .bind(event_id)
    .bind(filename)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| (r.get("data"), r.get("content_type"))))
}

/// Preload the sourcemaps the event's exception frames can use (returns debug_id -> SourceMap map).
pub async fn preload_sourcemaps(
    pool: &DbPool,
    payload: &serde_json::Value,
    project_id: u64,
) -> std::collections::HashMap<String, ::sourcemap::SourceMap> {
    let debug_ids = crate::ingest::event_data::needed_debug_ids(payload);
    if debug_ids.is_empty() {
        return std::collections::HashMap::new();
    }

    match crate::ingest::sourcemap::load_sourcemaps(pool, &debug_ids, project_id).await {
        Ok(map) => map,
        Err(e) => {
            tracing::warn!("failed to load sourcemaps: {e}");
            std::collections::HashMap::new()
        }
    }
}

pub fn get_event_detail_data(
    event: &EventDetail,
    supplements: EventSupplements,
    sourcemap_resolver: Option<&crate::ingest::event_data::FrameResolver>,
) -> ExtractedEventData {
    let exceptions = crate::ingest::event_data::extract_exceptions(
        &event.payload,
        supplements.commit_sha.as_deref(),
        &supplements.repos,
        sourcemap_resolver,
    );
    let breadcrumbs = crate::ingest::event_data::extract_breadcrumbs(&event.payload);
    let tags = crate::ingest::event_data::extract_tags(&event.payload);
    let contexts = crate::ingest::event_data::extract_contexts(&event.payload);
    let request = crate::ingest::event_data::extract_request(&event.payload);
    let user = crate::ingest::event_data::extract_user(&event.payload);
    let summary_tags = crate::ingest::event_data::extract_summary_tags(&tags, &contexts);
    let raw_json = render_raw_json(&event.payload, Some(&event.event_id));

    let own_feedback = (event.item_type == crate::ingest::models::ItemType::UserReport)
        .then(|| extract_user_feedback(&event.payload))
        .filter(|f| f.has_any());

    let measurements = crate::ingest::event_data::extract_measurements(&event.payload);

    ExtractedEventData {
        summary_tags,
        exceptions,
        breadcrumbs,
        tags,
        contexts,
        request,
        user,
        event_nav: supplements.event_nav,
        attachments: supplements.attachments,
        user_reports: supplements.user_reports,
        own_feedback,
        measurements,
        raw_json,
    }
}

/// Payloads of profile/replay item types run to tens of megabytes; the rendered
/// page would carry the pretty-printed copy plus its HTML-escaped render.
const MAX_RAW_JSON_BYTES: usize = 256 * 1024;

/// Pretty-print a payload for display, bounded at [`MAX_RAW_JSON_BYTES`].
/// Pass `full_payload_event_id` only when `GET /api/v1/events/{event_id}/` can
/// actually serve this payload: it decodes stored bytes as JSON, which replay
/// recordings and videos are not.
pub(crate) fn render_raw_json(
    payload: &serde_json::Value,
    full_payload_event_id: Option<&str>,
) -> String {
    let mut writer = BoundedWriter {
        buf: Vec::new(),
        limit: MAX_RAW_JSON_BYTES,
        total: 0,
    };
    if serde_json::to_writer_pretty(&mut writer, payload).is_err() {
        return "{}".to_string();
    }

    let shown = match std::str::from_utf8(&writer.buf) {
        Ok(s) => s,
        Err(e) => std::str::from_utf8(&writer.buf[..e.valid_up_to()]).unwrap_or(""),
    };

    if writer.total <= writer.limit {
        return shown.to_string();
    }

    let shown_kib = shown.len() / 1024;
    let total_kib = writer.total / 1024;
    match full_payload_event_id {
        Some(event_id) => format!(
            "{shown}\n\n[truncated: showing {shown_kib} KiB of {total_kib} KiB - fetch the full payload from GET /api/v1/events/{event_id}/]"
        ),
        None => format!("{shown}\n\n[truncated: showing {shown_kib} KiB of {total_kib} KiB]"),
    }
}

/// Keeps the first `limit` bytes, counts the rest.
struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    total: usize,
}

impl std::io::Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.total = self.total.saturating_add(data.len());
        if self.buf.len() < self.limit {
            let take = (self.limit - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Pull feedback fields from a user-report payload. Handles the classic
/// top-level shape (`name`/`email`/`comments`/`event_id`) and falls back to the
/// newer `contexts.feedback` shape.
fn extract_user_feedback(payload: &serde_json::Value) -> crate::queries::types::UserFeedback {
    let fb = payload.get("contexts").and_then(|c| c.get("feedback"));
    let str_at = |obj: Option<&serde_json::Value>, key: &str| -> Option<String> {
        obj.and_then(|o| o.get(key))
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    crate::queries::types::UserFeedback {
        name: str_at(Some(payload), "name").or_else(|| str_at(fb, "name")),
        email: str_at(Some(payload), "email").or_else(|| str_at(fb, "contact_email")),
        comments: str_at(Some(payload), "comments").or_else(|| str_at(fb, "message")),
        event_id: str_at(Some(payload), "event_id").or_else(|| str_at(fb, "associated_event_id")),
    }
}

async fn get_project_repos(pool: &DbPool, project_id: u64) -> Result<Vec<ProjectRepo>> {
    let rows = sqlx::query(sql!(
        "SELECT id, project_id, repo_url, forge_type, forge_type_override, url_template,
                stack_path_prefix
         FROM project_repos WHERE project_id = ?1 ORDER BY id"
    ))
    .bind(project_id as i64)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|r| ProjectRepo {
            id: r.get("id"),
            project_id: r.get::<i64, _>("project_id") as u64,
            repo_url: r.get("repo_url"),
            forge_type: r.get("forge_type"),
            forge_type_override: r.get("forge_type_override"),
            url_template: r.get("url_template"),
            stack_path_prefix: r.get("stack_path_prefix"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn insert_user_report(pool: &DbPool, event_id: &str, project_id: i64, comments: &str) {
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, parent_event_id)
             VALUES (?1, 'user_report', ?2, 'testkey', 1000, 1000, 'ur-parent')"
        ))
        .bind(event_id)
        .bind(project_id)
        .execute(pool)
        .await
        .unwrap();
        let payload = serde_json::to_vec(&json!({"comments": comments})).unwrap();
        crate::queries::test_helpers::insert_test_payload(
            pool,
            event_id,
            &zstd::encode_all(payload.as_slice(), 3).unwrap(),
        )
        .await;
    }

    #[tokio::test]
    async fn attachments_are_listed_with_their_size() {
        use crate::queries::test_helpers::*;
        let pool = open_test_db().await;
        insert_test_event(&pool, "att-1", 1, 100, None, None, None).await;
        sqlx::query(sql!(
            "INSERT INTO attachments (event_id, filename, data) VALUES ('att-1', 'a.txt', ?1)"
        ))
        .bind(b"hello".as_slice())
        .execute(&pool)
        .await
        .unwrap();

        let listed = list_attachments_for_event(&pool, "att-1").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].filename.as_str(), listed[0].size), ("a.txt", 5));
    }

    #[tokio::test]
    async fn user_reports_from_another_project_are_not_listed() {
        let pool = crate::db::open_test_pool().await;
        crate::queries::test_helpers::insert_test_event(
            &pool,
            "ur-parent",
            1,
            1000,
            None,
            None,
            None,
        )
        .await;
        insert_user_report(&pool, "ur-own", 1, "mine").await;
        insert_user_report(&pool, "ur-foreign", 2, "planted").await;

        let reports = list_user_reports_for_event(&pool, 1, "ur-parent")
            .await
            .unwrap();
        let comments: Vec<_> = reports.iter().map(|r| r.comments.as_deref()).collect();
        assert_eq!(comments, vec![Some("mine")]);
    }

    async fn seed_issue_events(pool: &DbPool, events: &[(&str, i64)]) {
        for (event_id, timestamp) in events {
            crate::queries::test_helpers::insert_test_event(
                pool,
                event_id,
                1,
                *timestamp,
                Some("fp-nav"),
                None,
                None,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn adjacent_total_reads_the_issue_event_count() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        seed_issue_events(&pool, &[("ev-a", 100), ("ev-b", 200), ("ev-c", 300)]).await;
        crate::queries::test_helpers::insert_test_issue(
            &pool,
            "fp-nav",
            1,
            None,
            None,
            100,
            300,
            7,
            "unresolved",
        )
        .await;

        let nav = get_adjacent_events(&pool, 1, "fp-nav", 200, "ev-b")
            .await
            .unwrap();
        assert_eq!(nav.total, 7);
    }

    #[tokio::test]
    async fn adjacent_total_is_zero_without_an_issue_row() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        seed_issue_events(&pool, &[("ev-a", 100), ("ev-b", 200)]).await;

        let nav = get_adjacent_events(&pool, 1, "fp-nav", 200, "ev-b")
            .await
            .unwrap();
        assert_eq!(nav.total, 0);
        assert_eq!(nav.next_event_id.as_deref(), Some("ev-a"));
    }

    #[tokio::test]
    async fn adjacent_events_walk_newest_to_oldest() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let events = [("ev-d", 300), ("ev-b", 200), ("ev-c", 200), ("ev-a", 100)];
        seed_issue_events(&pool, &events).await;
        let ts = |id: &str| events.iter().find(|(e, _)| *e == id).unwrap().1;

        let mut forward = vec!["ev-d".to_string()];
        while let Some(next) = get_adjacent_events(
            &pool,
            1,
            "fp-nav",
            ts(forward.last().unwrap()),
            forward.last().unwrap(),
        )
        .await
        .unwrap()
        .next_event_id
        {
            assert!(forward.len() < events.len(), "walk repeats: {forward:?}");
            forward.push(next);
        }
        assert_eq!(forward, ["ev-d", "ev-b", "ev-c", "ev-a"]);

        let mut back = vec!["ev-a".to_string()];
        while let Some(prev) = get_adjacent_events(
            &pool,
            1,
            "fp-nav",
            ts(back.last().unwrap()),
            back.last().unwrap(),
        )
        .await
        .unwrap()
        .prev_event_id
        {
            assert!(back.len() < events.len(), "walk repeats: {back:?}");
            back.push(prev);
        }
        assert_eq!(back, ["ev-a", "ev-c", "ev-b", "ev-d"]);
    }

    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test]
    async fn adjacent_events_range_the_fingerprint_index() {
        use crate::queries::test_helpers::*;

        let pool = open_test_db().await;
        bulk_insert_error_events(&pool, 3000, 1000, "fp-nav").await;
        sqlx::query("UPDATE events SET timestamp = CAST(SUBSTR(event_id, 6) AS BIGINT)")
            .execute(&pool)
            .await
            .unwrap();

        let mut tx = plan_tx(&pool, &["events", "issues"]).await;
        let plan = query_plan(&mut *tx, ADJACENT_EVENTS_SQL, |q| {
            q.bind("fp-nav").bind(1500i64).bind("bulk-1500").bind(1i64)
        })
        .await;
        for bound in ["timestamp\" >= ", "timestamp\" <= "] {
            assert!(
                plan.iter()
                    .any(|d| d.contains("Index Cond") && d.contains(bound)),
                "{bound}: {plan:#?}"
            );
        }
        assert!(
            plan.iter().any(|d| d.contains("idx_events_fingerprint")),
            "{plan:#?}"
        );
    }

    #[test]
    fn extracts_classic_user_report_fields() {
        let p = json!({"event_id":"abc","name":"Maria","email":"m@x.com","comments":"broken"});
        let f = extract_user_feedback(&p);
        assert_eq!(f.name.as_deref(), Some("Maria"));
        assert_eq!(f.email.as_deref(), Some("m@x.com"));
        assert_eq!(f.comments.as_deref(), Some("broken"));
        assert_eq!(f.event_id.as_deref(), Some("abc"));
        assert!(f.has_any());
    }

    #[test]
    fn falls_back_to_feedback_context() {
        let p = json!({"contexts":{"feedback":{
            "name":"Bob","contact_email":"b@x.com","message":"hi","associated_event_id":"e1"}}});
        let f = extract_user_feedback(&p);
        assert_eq!(f.name.as_deref(), Some("Bob"));
        assert_eq!(f.email.as_deref(), Some("b@x.com"));
        assert_eq!(f.comments.as_deref(), Some("hi"));
        assert_eq!(f.event_id.as_deref(), Some("e1"));
    }

    #[test]
    fn empty_when_no_feedback_fields() {
        assert!(!extract_user_feedback(&json!({"foo": "bar"})).has_any());
    }

    #[tokio::test]
    async fn preload_loads_only_maps_a_frame_can_use() {
        use crate::ingest::sourcemap::{store_sourcemap, SourcemapEntry};

        let pool = crate::queries::test_helpers::open_test_db().await;
        let ids = ["aaaaaaaa0001", "bbbbbbbb0002", "cccccccc0003"];
        for id in ids {
            let entry = SourcemapEntry {
                debug_id: id.into(),
                source_url: None,
                data: br#"{"version":3,"sources":["a.ts"],"names":[],"mappings":"AAAA"}"#.to_vec(),
            };
            store_sourcemap(&pool, &entry, 1).await.unwrap();
        }
        let images: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!({"type": "sourcemap", "code_file": format!("https://x/{i}.js"), "debug_id": id}))
            .collect();
        let payload = json!({
            "exception": {"values": [{"stacktrace": {"frames": [
                {"filename": "https://x/1.js", "lineno": 1, "colno": 1},
            ]}}]},
            "debug_meta": {"images": images},
        });

        let maps = preload_sourcemaps(&pool, &payload, 1).await;
        assert_eq!(maps.keys().collect::<Vec<_>>(), vec!["bbbbbbbb0002"]);
    }

    #[test]
    fn small_payload_renders_untruncated() {
        let out = render_raw_json(&json!({"a": 1}), Some("e1"));
        assert_eq!(out, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn oversized_payload_is_truncated_with_notice() {
        let big = json!({"blob": "x".repeat(MAX_RAW_JSON_BYTES * 2)});
        let out = render_raw_json(&big, Some("e1"));
        assert!(out.len() < MAX_RAW_JSON_BYTES + 512);
        assert!(out.contains("[truncated: showing 256 KiB of 512 KiB"));
        assert!(out.contains("/api/v1/events/e1/"));
    }

    #[test]
    fn truncation_notice_omits_endpoint_when_unavailable() {
        let big = json!({"blob": "x".repeat(MAX_RAW_JSON_BYTES * 2)});
        let out = render_raw_json(&big, None);
        assert!(out.contains("[truncated: showing 256 KiB of 512 KiB]"));
        assert!(!out.contains("/api/v1/events/"));
    }

    #[test]
    fn truncation_does_not_split_utf8() {
        let big = json!({"blob": "é".repeat(MAX_RAW_JSON_BYTES)});
        let out = render_raw_json(&big, Some("e1"));
        assert!(out.contains("[truncated:"));
    }
}
