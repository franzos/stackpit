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
    let start = last_ts.map(|ts| {
        chrono::DateTime::from_timestamp(ts.saturating_sub(300), 0)
            .unwrap_or_default()
            .to_rfc3339()
    });

    println!(
        "\n[{}] syncing events{}...",
        project.slug,
        start
            .as_ref()
            .map(|s| format!(" from {s}"))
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
                break;
            }
        }

        let page = client
            .list_events(org, &project.slug, start.as_deref(), cursor.as_deref())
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
