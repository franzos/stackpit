use crate::db::DbPool;
use crate::ingest::models::StorableEvent;
use crate::queries;
use crate::sync::client::{SentryClient, SentryProject};
use crate::sync::state;
use crate::sync::transform;
use anyhow::Result;

pub async fn sync_project_events(
    pool: &DbPool,
    client: &SentryClient,
    org: &str,
    project: &SentryProject,
    max_pages: Option<u32>,
) -> Result<()> {
    let state_key = format!("sync:{}:{}:last_timestamp", org, project.slug);
    let last_ts = state::get_checkpoint(pool, &state_key).await?;

    // Back up 5 minutes from the checkpoint to catch stragglers.
    let range = last_ts.map(|ts| {
        let start = chrono::DateTime::from_timestamp(ts.saturating_sub(300), 0).unwrap_or_default();
        (query_time(start), query_time(chrono::Utc::now()))
    });
    let range = range.as_ref().map(|(s, e)| (s.as_str(), e.as_str()));

    println!(
        "\n[{}] syncing events{}...",
        project.slug,
        range
            .map(|(start, _)| format!(" from {start}"))
            .unwrap_or_default()
    );

    let cursor_key = format!("sync:{}:{}:last_cursor", org, project.slug);
    let mut cursor: Option<String> = state::get_checkpoint_str(pool, &cursor_key).await?;
    if cursor.is_some() {
        println!("  resuming from saved cursor");
    }
    let mut pages: u32 = 0;
    let mut fetched: u64 = 0;
    let mut inserted: u64 = 0;
    let mut max_timestamp: Option<i64> = last_ts;

    loop {
        if let Some(max) = max_pages {
            if pages >= max {
                println!("  reached max pages ({max}), stopping");
                // Pages run newest first: saving the timestamp here would skip the older ones left.
                return Ok(());
            }
        }

        let page = client
            .list_events(org, &project.slug, range, cursor.as_deref())
            .await?;

        if page.events.is_empty() {
            break;
        }

        let page_count = page.events.len();
        fetched += page_count as u64;

        for sentry_event in &page.events {
            let storable = transform::to_storable_event(sentry_event, project.id)?;
            if store_synced_event(pool, &storable).await? {
                inserted += 1;
            }

            // Stash the Sentry groupID so status sync can match later.
            if let (Some(ref fp), Some(group_id)) = (
                &storable.fingerprint,
                sentry_event.json.get("groupID").and_then(|v| v.as_str()),
            ) {
                queries::issues::set_sentry_group_id(pool, storable.project_id, fp, group_id)
                    .await?;
            }

            if let Some(ts) = sentry_event.timestamp() {
                max_timestamp = Some(max_timestamp.map_or(ts, |prev: i64| prev.max(ts)));
            }
        }

        pages += 1;
        println!("  page {pages} | {fetched} fetched | {inserted} new");

        // Persist the cursor so a mid-run failure can resume.
        if let Some(ref c) = page.next_cursor {
            state::set_checkpoint(pool, &cursor_key, c).await?;
        }

        if !page.has_next {
            break;
        }

        cursor = page.next_cursor;
    }

    if let Some(ts) = max_timestamp {
        state::set_checkpoint(pool, &state_key, &ts.to_string()).await?;
    }

    state::clear_checkpoint(pool, &cursor_key).await?;

    println!(
        "[{}] events: {fetched} fetched, {inserted} new",
        project.slug
    );
    Ok(())
}

/// `Z` rather than `+00:00`: the value goes into a query string unencoded.
fn query_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Store a synced event and, when it is new, its issue. Returns whether the event was new.
async fn store_synced_event(pool: &DbPool, storable: &StorableEvent) -> Result<bool> {
    let mut tx = crate::db::begin_write(pool).await?;
    let is_new = queries::event_writes::insert_event_row(&mut tx, storable).await?;
    if is_new {
        queries::event_writes::upsert_issue_from_event(&mut tx, storable).await?;
    }
    tx.commit().await?;
    Ok(is_new)
}

#[cfg(all(test, feature = "sqlite", not(feature = "postgres")))]
mod tests {
    use super::*;
    use crate::db::sql;
    use crate::ingest::models::ItemType;
    use axum::extract::{Query as UrlQuery, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};
    use parking_lot::Mutex;
    use std::sync::Arc;

    type Query = std::collections::HashMap<String, String>;

    const PAGE: usize = 2;

    /// Sentry's project events endpoint: newest first, `start` and `end` only as a pair, and a
    /// cursor that is an offset into the filtered list.
    #[derive(Clone, Default)]
    struct FakeSentry {
        events: Arc<Mutex<Vec<(String, i64)>>>,
        queries: Arc<Mutex<Vec<Query>>>,
    }

    impl FakeSentry {
        fn add(&self, id: &str, ts: i64) {
            self.events.lock().push((id.to_string(), ts));
        }

        fn take_queries(&self) -> Vec<Query> {
            std::mem::take(&mut *self.queries.lock())
        }

        async fn serve(&self) -> SentryClient {
            let app = Router::new()
                .route("/api/0/projects/acme/svc/events/", get(Self::list))
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            SentryClient::new(&format!("http://{addr}"), "token").unwrap()
        }

        async fn list(State(fake): State<Self>, UrlQuery(query): UrlQuery<Query>) -> Response {
            fake.queries.lock().push(query.clone());
            let time = |key: &str| {
                query
                    .get(key)
                    .map(|v| chrono::DateTime::parse_from_rfc3339(v).map(|t| t.timestamp()))
                    .transpose()
            };
            let range = match (time("start"), time("end")) {
                (Ok(None), Ok(None)) => i64::MIN..i64::MAX,
                (Ok(Some(start)), Ok(Some(end))) if start < end => start..end,
                _ => return StatusCode::BAD_REQUEST.into_response(),
            };
            let offset: usize = query
                .get("cursor")
                .map_or(0, |c| c.split(':').nth(1).unwrap().parse().unwrap());

            let mut events = fake.events.lock().clone();
            events.retain(|(_, ts)| range.contains(ts));
            events.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
            let more = events.len() > offset + PAGE;
            let page: Vec<_> = events
                .iter()
                .skip(offset)
                .take(PAGE)
                .map(|(id, ts)| {
                    let at = chrono::DateTime::from_timestamp(*ts, 0).unwrap();
                    serde_json::json!({"eventID": id, "dateCreated": at.to_rfc3339()})
                })
                .collect();
            let link = format!(
                "<http://sentry/>; rel=\"next\"; results=\"{more}\"; cursor=\"0:{}:0\"",
                offset + PAGE
            );
            ([("link", link)], Json(page)).into_response()
        }
    }

    fn project() -> SentryProject {
        SentryProject {
            id: 1,
            slug: "svc".to_string(),
            name: "svc".to_string(),
            platform: None,
        }
    }

    async fn stored_ids(pool: &DbPool) -> Vec<String> {
        sqlx::query_scalar(sql!("SELECT event_id FROM events ORDER BY event_id"))
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn incremental_sync_sends_start_and_end() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let fake = FakeSentry::default();
        let client = fake.serve().await;
        // 2023-11-14T22:13:20Z
        let newest = 1_700_000_000;
        fake.add("e1", newest);

        sync_project_events(&pool, &client, "acme", &project(), None)
            .await
            .unwrap();
        let first = fake.take_queries();
        assert_eq!(first.len(), 1);
        assert!(!first[0].contains_key("start") && !first[0].contains_key("end"));

        fake.add("e2", newest + 60);
        fake.add("e3", newest + 120);
        let before = chrono::Utc::now().timestamp();
        sync_project_events(&pool, &client, "acme", &project(), None)
            .await
            .unwrap();

        let second = fake.take_queries();
        assert_eq!(second.len(), 2, "three events are two pages");
        assert_eq!(second[0]["start"], "2023-11-14T22:08:20Z");
        let end = &second[0]["end"];
        assert!(end.ends_with('Z'), "{end}");
        let end_ts = chrono::DateTime::parse_from_rfc3339(end)
            .unwrap()
            .timestamp();
        assert!((before..=chrono::Utc::now().timestamp()).contains(&end_ts));
        for key in ["start", "end"] {
            assert_eq!(second[0][key], second[1][key], "one range for every page");
        }
        assert_eq!(stored_ids(&pool).await, ["e1", "e2", "e3"]);
    }

    #[tokio::test]
    async fn max_pages_keeps_the_cursor() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let fake = FakeSentry::default();
        let client = fake.serve().await;
        let (ts_key, cursor_key) = ("sync:acme:svc:last_timestamp", "sync:acme:svc:last_cursor");
        let base = chrono::Utc::now().timestamp() - 10_000;
        state::set_checkpoint(&pool, ts_key, &base.to_string())
            .await
            .unwrap();
        for n in 1..=5 {
            fake.add(&format!("e{n}"), base + n * 1000);
        }

        sync_project_events(&pool, &client, "acme", &project(), Some(1))
            .await
            .unwrap();
        let first = fake.take_queries();
        assert_eq!(stored_ids(&pool).await, ["e4", "e5"]);
        assert_eq!(
            state::get_checkpoint(&pool, ts_key).await.unwrap(),
            Some(base)
        );
        let cursor = state::get_checkpoint_str(&pool, cursor_key).await.unwrap();
        assert_eq!(cursor.as_deref(), Some("0:2:0"));

        // A new event shifts every offset by one before the second run resumes.
        fake.add("e6", base + 6000);
        sync_project_events(&pool, &client, "acme", &project(), None)
            .await
            .unwrap();
        let second = fake.take_queries();
        assert_eq!(second[0]["cursor"], "0:2:0");
        assert_eq!(second[0]["start"], first[0]["start"]);
        assert_eq!(stored_ids(&pool).await, ["e1", "e2", "e3", "e4", "e5"]);
        let cursor = state::get_checkpoint_str(&pool, cursor_key).await.unwrap();
        assert_eq!(cursor, None);

        // The checkpoint is the resumed run's newest event, so e6 is still ahead of it.
        sync_project_events(&pool, &client, "acme", &project(), None)
            .await
            .unwrap();
        assert_eq!(
            stored_ids(&pool).await,
            ["e1", "e2", "e3", "e4", "e5", "e6"]
        );
    }

    #[tokio::test]
    async fn failed_issue_upsert_leaves_no_event() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        sqlx::query("DROP TABLE issue_tag_values")
            .execute(&pool)
            .await
            .unwrap();

        let mut event = StorableEvent::new(
            "sync1".to_string(),
            ItemType::Event,
            serde_json::to_vec(&serde_json::json!({"message": "hi"})).unwrap(),
            1,
            "k".to_string(),
        );
        event.fingerprint = Some("fp-sync".to_string());
        event.tags = vec![("browser".to_string(), "chrome".to_string())];

        assert!(store_synced_event(&pool, &event).await.is_err());

        let events: i64 = sqlx::query_scalar(sql!("SELECT COUNT(*) FROM events"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
    }
}
