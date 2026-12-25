use std::collections::HashSet;

use anyhow::Result;
use sqlx::Row;

use crate::domain::IssueStatus;

use super::retention::{pause, CHUNK_LIMIT, ROW_ID};
use super::types::{EventFilter, IssueFilter};

use crate::db::DbPool;

/// The `received_at` column default, which Postgres rounds up past the half second.
#[cfg(feature = "sqlite")]
const NOW_SQL: &str = "SELECT unixepoch()";
#[cfg(not(feature = "sqlite"))]
const NOW_SQL: &str = "SELECT EXTRACT(EPOCH FROM NOW())::BIGINT";

/// The database's current time, to pass as `started` to the deletes below.
pub async fn delete_cutoff(pool: &DbPool) -> Result<i64> {
    Ok(sqlx::query_scalar(NOW_SQL).fetch_one(pool).await?)
}

/// Limits a delete to events stored by `started`, so arriving events can't keep its loop going.
fn push_received_by(qb: &mut sqlx::QueryBuilder<crate::db::Db>, started: i64) {
    // Unary `+` keeps SQLite off `idx_events_received`, which would match nearly every row.
    qb.push(" AND +events.received_at <= ");
    qb.push_bind(started);
}

/// Resolve a filter down to a list of fingerprints.
async fn fingerprints_by_filter(
    pool: &DbPool,
    project_id: u64,
    filter: &IssueFilter,
    since: Option<i64>,
) -> Result<Vec<String>> {
    let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(
        "SELECT fingerprint FROM issues WHERE project_id = ",
    );
    qb.push_bind(project_id as i64);

    super::issues::push_issue_filter_conditions(&mut qb, project_id, filter, since);

    let rows = qb.build().fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|row| row.get::<String, _>(0))
        .collect())
}

/// Returns the subset of `fingerprints` that belong to `project_id`.
/// Prevents callers from supplying foreign fingerprints to bypass project scope.
async fn filter_fingerprints_to_project(
    pool: &DbPool,
    fingerprints: &[String],
    project_id: u64,
) -> Result<Vec<String>> {
    if fingerprints.is_empty() {
        return Ok(vec![]);
    }
    let mut fps = Vec::new();
    for chunk in fingerprints.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(
            "SELECT fingerprint FROM issues WHERE project_id = ",
        );
        qb.push_bind(project_id as i64);
        qb.push(" AND fingerprint IN (");
        let mut sep = qb.separated(", ");
        for fp in chunk {
            sep.push_bind(fp.as_str());
        }
        qb.push(")");
        let rows = qb.build().fetch_all(pool).await?;
        fps.extend(rows.into_iter().map(|r| r.get::<String, _>(0)));
    }
    Ok(fps)
}

/// Narrows to `project_id` and to the projects of `org_ids`, which must not be empty.
fn push_event_scope(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
) {
    if let Some(pid) = project_id {
        qb.push(" AND project_id = ");
        qb.push_bind(pid as i64);
    }
    if let Some(org_ids) = org_ids {
        qb.push(" AND ");
        super::push_org_scope_predicate(qb, "project_id", org_ids);
    }
}

/// Whether any of `ids` is an event [`bulk_delete_events`] would leave out for
/// the same `project_id` and `org_ids`. Ids that match no event don't count.
pub async fn any_event_outside_scope(
    pool: &DbPool,
    ids: &[String],
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
) -> Result<bool> {
    if org_ids.is_some_and(<[i64]>::is_empty) {
        return Ok(!ids.is_empty());
    }
    for chunk in ids.chunks(500) {
        let mut qb =
            sqlx::QueryBuilder::<crate::db::Db>::new("SELECT 1 FROM events WHERE event_id IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(id.as_str());
        }
        qb.push(") AND NOT (1 = 1");
        push_event_scope(&mut qb, project_id, org_ids);
        qb.push(") LIMIT 1");
        if qb.build().fetch_optional(pool).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Delete events by IDs or filter, within `project_id` and the projects of
/// `org_ids`. `org_ids = None` is every org; an empty list deletes nothing.
/// A filter only matches events received by `started`.
pub async fn bulk_delete_events(
    pool: &DbPool,
    ids: Option<&[String]>,
    filter: Option<&EventFilter>,
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
    started: i64,
) -> Result<u64> {
    bulk_delete_events_chunked(pool, ids, filter, project_id, org_ids, started, CHUNK_LIMIT).await
}

async fn bulk_delete_events_chunked(
    pool: &DbPool,
    ids: Option<&[String]>,
    filter: Option<&EventFilter>,
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
    started: i64,
    chunk_limit: i64,
) -> Result<u64> {
    if org_ids.is_some_and(<[i64]>::is_empty) {
        return Ok(0);
    }

    if let Some(ids) = ids {
        if ids.is_empty() {
            return Ok(0);
        }

        // Collect distinct issue keys that will be affected before deleting.
        let mut affected_fps: Vec<(i64, String)> = Vec::new();
        for chunk in ids.chunks(500) {
            let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(
                "SELECT DISTINCT project_id, fingerprint FROM events WHERE fingerprint IS NOT NULL AND event_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id.as_str());
            }
            qb.push(")");
            push_event_scope(&mut qb, project_id, org_ids);
            let rows = qb.build().fetch_all(pool).await?;
            affected_fps.extend(
                rows.into_iter()
                    .map(|row| (row.get::<i64, _>(0), row.get::<String, _>(1))),
            );
        }

        // Delete one id-chunk per short transaction so the writer actor can interleave.
        let id_chunks: Vec<&[String]> = ids.chunks(500).collect();
        let mut deleted: u64 = 0;
        for (i, chunk) in id_chunks.iter().enumerate() {
            let mut tx = pool.begin().await?;
            let mut qb =
                sqlx::QueryBuilder::<crate::db::Db>::new("DELETE FROM events WHERE event_id IN (");
            let mut sep = qb.separated(", ");
            for id in *chunk {
                sep.push_bind(id.as_str());
            }
            qb.push(")");
            push_event_scope(&mut qb, project_id, org_ids);
            deleted += qb.build().execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;

            if i + 1 < id_chunks.len() {
                pause().await;
            }
        }

        if deleted > 0 {
            super::retention::reconcile_after_event_delete(pool, &affected_fps).await?;
        }

        Ok(deleted)
    } else if let Some(filter) = filter {
        let filter = EventFilter {
            project_id: project_id.or(filter.project_id),
            ..filter.clone()
        };

        if filter.is_unfiltered() && org_ids.is_none() {
            return Ok(0);
        }

        // Collect distinct issue keys that will be affected before deleting.
        let mut sel_qb = sqlx::QueryBuilder::<crate::db::Db>::new(
            "SELECT DISTINCT project_id, fingerprint FROM events",
        );
        super::events::push_event_filter_conditions(&mut sel_qb, &filter, org_ids);
        push_received_by(&mut sel_qb, started);
        let affected_fps: Vec<(i64, String)> = sel_qb
            .build()
            .fetch_all(pool)
            .await?
            .into_iter()
            .filter_map(|row| {
                row.get::<Option<String>, _>(1)
                    .map(|fp| (row.get::<i64, _>(0), fp))
            })
            .collect();

        // Chunked delete: each chunk is its own short transaction so the writer actor can interleave flushes, with scoping entirely in the inner SELECT so the outer DELETE only touches in-scope rows.
        let mut deleted: u64 = 0;
        loop {
            let mut tx = pool.begin().await?;
            let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(format!(
                "DELETE FROM events WHERE {ROW_ID} IN (SELECT {ROW_ID} FROM events"
            ));
            super::events::push_event_filter_conditions(&mut qb, &filter, org_ids);
            push_received_by(&mut qb, started);
            qb.push(" LIMIT ");
            qb.push_bind(chunk_limit);
            qb.push(")");

            let n = qb.build().execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
            deleted += n;

            if n < chunk_limit as u64 {
                break;
            }
            pause().await;
        }

        if deleted > 0 {
            super::retention::reconcile_after_event_delete(pool, &affected_fps).await?;
        }

        Ok(deleted)
    } else {
        Ok(0)
    }
}

/// Delete issues and all their events -- by fingerprints or by filter.
/// An issue that receives events after `started` stays, with only those events.
pub async fn bulk_delete_issues(
    pool: &DbPool,
    fingerprints: Option<&[String]>,
    filter: Option<&IssueFilter>,
    project_id: u64,
    since: Option<i64>,
    started: i64,
) -> Result<u64> {
    bulk_delete_issues_chunked(
        pool,
        fingerprints,
        filter,
        project_id,
        since,
        started,
        CHUNK_LIMIT,
    )
    .await
}

async fn bulk_delete_issues_chunked(
    pool: &DbPool,
    fingerprints: Option<&[String]>,
    filter: Option<&IssueFilter>,
    project_id: u64,
    since: Option<i64>,
    started: i64,
    chunk_limit: i64,
) -> Result<u64> {
    let fps: Vec<String> = if let Some(fps) = fingerprints {
        // Constrain to project_id before acting; prevents cross-project id injection.
        filter_fingerprints_to_project(pool, fps, project_id).await?
    } else if let Some(filter) = filter {
        fingerprints_by_filter(pool, project_id, filter, since).await?
    } else {
        return Ok(0);
    };

    if fps.is_empty() {
        return Ok(0);
    }

    // An issue first seen after `started` loses no events, so it keeps its tags and users.
    let mut lost_events: HashSet<String> = HashSet::new();
    // Event deletion is the unbounded part (one fingerprint can own hundreds of thousands of events), so delete in row-chunks, each its own short transaction, with project_id + fingerprint scoping inside every inner SELECT.
    for chunk in fps.chunks(500) {
        loop {
            let mut tx = pool.begin().await?;
            let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(format!(
                "DELETE FROM events WHERE {ROW_ID} IN (SELECT {ROW_ID} FROM events WHERE project_id = "
            ));
            qb.push_bind(project_id as i64);
            qb.push(" AND fingerprint IN (");
            let mut sep = qb.separated(", ");
            for fp in chunk {
                sep.push_bind(fp.as_str());
            }
            qb.push(")");
            push_received_by(&mut qb, started);
            qb.push(" LIMIT ");
            qb.push_bind(chunk_limit);
            qb.push(") RETURNING fingerprint");

            let rows = qb.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            let n = rows.len();
            lost_events.extend(rows.into_iter().map(|row| row.get::<String, _>(0)));

            if n < chunk_limit as usize {
                break;
            }
            pause().await;
        }
    }

    let keys: Vec<(i64, String)> = fps.into_iter().map(|fp| (project_id as i64, fp)).collect();
    let lost_events: Vec<(i64, String)> = lost_events
        .into_iter()
        .map(|fp| (project_id as i64, fp))
        .collect();
    let mut tx = pool.begin().await?;
    super::retention::lock_issues(&mut tx, &keys).await?;
    for chunk in lost_events.chunks(500) {
        forget_deleted_history(&mut tx, chunk).await?;
    }
    let deleted = super::retention::reconcile_affected_issues(&mut tx, &keys).await?;
    tx.commit().await?;

    #[cfg(feature = "sqlite")]
    if deleted > 0 {
        if let Err(e) = super::retention::incremental_vacuum(pool).await {
            tracing::warn!("bulk_delete_issues: incremental_vacuum failed: {e}");
        }
    }

    Ok(deleted)
}

/// Resets what issues kept from their deleted events: tag counts, users and first seen.
async fn forget_deleted_history(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    keys: &[(i64, String)],
) -> Result<()> {
    let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new("DELETE FROM issue_tag_values WHERE ");
    super::retention::push_pair_in_list(&mut qb, keys);
    qb.build().execute(&mut **tx).await?;

    let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(
        "UPDATE issues SET user_hll = NULL, first_seen = COALESCE((
            SELECT MIN(timestamp) FROM events
            WHERE events.project_id = issues.project_id AND events.fingerprint = issues.fingerprint
        ), first_seen) WHERE ",
    );
    super::retention::push_pair_in_list(&mut qb, keys);
    qb.build().execute(&mut **tx).await?;
    Ok(())
}

/// Bulk status update -- by fingerprints or by filter.
pub async fn bulk_update_issue_status(
    pool: &DbPool,
    fingerprints: Option<&[String]>,
    filter: Option<&IssueFilter>,
    project_id: u64,
    since: Option<i64>,
    status: IssueStatus,
) -> Result<u64> {
    let fps: Vec<String> = if let Some(fps) = fingerprints {
        fps.to_vec()
    } else if let Some(filter) = filter {
        fingerprints_by_filter(pool, project_id, filter, since).await?
    } else {
        return Ok(0);
    };

    if fps.is_empty() {
        return Ok(0);
    }

    let mut updated: u64 = 0;
    for chunk in fps.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new("UPDATE issues SET status = ");
        qb.push_bind(status.as_str());
        qb.push(" WHERE project_id = ");
        qb.push_bind(project_id as i64);
        qb.push(" AND fingerprint IN (");
        let mut sep = qb.separated(", ");
        for fp in chunk {
            sep.push_bind(fp.as_str());
        }
        qb.push(")");
        updated += qb.build().execute(pool).await?.rows_affected();
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;
    use crate::queries::test_helpers::*;
    use sqlx::Row;

    async fn insert_test_org(pool: &DbPool, slug: &str) -> i64 {
        sqlx::query(sql!(
            "INSERT INTO organizations (slug, name) VALUES (?1, ?2)"
        ))
        .bind(slug)
        .bind(slug)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sql!("SELECT org_id FROM organizations WHERE slug = ?1"))
            .bind(slug)
            .fetch_one(pool)
            .await
            .unwrap()
            .get(0)
    }

    async fn insert_test_project(pool: &DbPool, project_id: i64, org_id: i64) {
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, org_id) VALUES (?1, ?2)"
        ))
        .bind(project_id)
        .bind(org_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn bulk_delete_events_by_ids() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), Some("A")).await;
        insert_test_event(&pool, "e2", 1, 200, Some("fp1"), Some("error"), Some("B")).await;
        insert_test_event(&pool, "e3", 1, 300, Some("fp1"), Some("error"), Some("C")).await;

        let deleted = bulk_delete_events(
            &pool,
            Some(&["e1".to_string(), "e2".to_string()]),
            None,
            None,
            None,
            i64::MAX,
        )
        .await
        .unwrap();
        assert_eq!(deleted, 2);

        let remaining: i64 = sqlx::query("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining, 1);
    }

    #[tokio::test]
    async fn bulk_delete_events_by_filter() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), Some("A")).await;
        insert_test_event(&pool, "e2", 1, 200, Some("fp1"), Some("warning"), Some("B")).await;
        insert_test_event(&pool, "e3", 2, 300, Some("fp2"), Some("error"), Some("C")).await;

        let filter = EventFilter {
            level: Some("error".to_string()),
            project_id: Some(1),
            ..Default::default()
        };
        let deleted = bulk_delete_events(&pool, None, Some(&filter), None, None, i64::MAX)
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let remaining: i64 = sqlx::query("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining, 2);
    }

    #[tokio::test]
    async fn bulk_delete_by_filter_matches_case_insensitively() {
        let pool = open_test_db().await;
        insert_test_event(
            &pool,
            "e1",
            1,
            100,
            Some("fpa"),
            Some("error"),
            Some("Connection Reset"),
        )
        .await;
        insert_test_event(
            &pool,
            "e2",
            1,
            200,
            Some("fpb"),
            Some("error"),
            Some("Disk Full"),
        )
        .await;
        insert_test_issue(
            &pool,
            "fpb",
            1,
            Some("Disk Full"),
            Some("error"),
            200,
            200,
            1,
            "unresolved",
        )
        .await;

        let events = EventFilter {
            query: Some("connection RESET".to_string()),
            project_id: Some(1),
            ..Default::default()
        };
        let deleted = bulk_delete_events(&pool, None, Some(&events), None, None, i64::MAX)
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let issues = IssueFilter {
            query: Some("disk FULL".to_string()),
            ..Default::default()
        };
        bulk_delete_issues(&pool, None, Some(&issues), 1, None, i64::MAX)
            .await
            .unwrap();
        let issue_count: i64 = sqlx::query("SELECT COUNT(*) FROM issues")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(issue_count, 0);
    }

    #[tokio::test]
    async fn bulk_delete_issues_by_fingerprints() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), Some("A")).await;
        insert_test_event(&pool, "e2", 1, 200, Some("fp2"), Some("error"), Some("B")).await;
        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("A"),
            Some("error"),
            100,
            100,
            1,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "fp2",
            1,
            Some("B"),
            Some("error"),
            200,
            200,
            1,
            "unresolved",
        )
        .await;

        let deleted =
            bulk_delete_issues(&pool, Some(&["fp1".to_string()]), None, 1, None, i64::MAX)
                .await
                .unwrap();
        assert_eq!(deleted, 1);

        let issue_count: i64 = sqlx::query("SELECT COUNT(*) FROM issues")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(issue_count, 1);

        // Events for fp1 should be gone too
        let event_count: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE fingerprint = 'fp1'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(event_count, 0);
    }

    #[tokio::test]
    async fn bulk_update_issue_status_by_fingerprints() {
        let pool = open_test_db().await;
        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("A"),
            Some("error"),
            100,
            100,
            1,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "fp2",
            1,
            Some("B"),
            Some("error"),
            200,
            200,
            1,
            "unresolved",
        )
        .await;

        let updated = bulk_update_issue_status(
            &pool,
            Some(&["fp1".to_string(), "fp2".to_string()]),
            None,
            1,
            None,
            IssueStatus::Resolved,
        )
        .await
        .unwrap();
        assert_eq!(updated, 2);

        let status: String = sqlx::query("SELECT status FROM issues WHERE fingerprint = 'fp1'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(status, "resolved");
    }

    // A by-filter delete that spans more than one chunk removes every targeted row, leaves other projects untouched, and reconciles the emptied issue.
    #[tokio::test]
    async fn bulk_delete_events_filter_spans_multiple_chunks() {
        let pool = open_test_db().await;
        for i in 0..5 {
            insert_test_event(
                &pool,
                &format!("m{i}"),
                1,
                100 + i,
                Some("fp1"),
                Some("error"),
                Some("A"),
            )
            .await;
        }
        insert_test_event(&pool, "keep", 2, 100, Some("fp2"), Some("error"), Some("B")).await;
        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("A"),
            Some("error"),
            100,
            104,
            5,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "fp2",
            2,
            Some("B"),
            Some("error"),
            100,
            100,
            1,
            "unresolved",
        )
        .await;

        let filter = EventFilter {
            level: Some("error".to_string()),
            project_id: Some(1),
            ..Default::default()
        };
        // chunk_limit 2 over 5 rows forces three chunks.
        let deleted =
            bulk_delete_events_chunked(&pool, None, Some(&filter), None, None, i64::MAX, 2)
                .await
                .unwrap();
        assert_eq!(deleted, 5);

        let p1: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE project_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(p1, 0, "all targeted rows gone");

        let p2: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE project_id = 2")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(p2, 1, "other project untouched");

        // fp1 emptied -> reconciled away; fp2 untouched.
        let fp1: Option<i64> =
            sqlx::query_scalar("SELECT event_count FROM issues WHERE fingerprint = 'fp1'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(fp1, None, "emptied issue reconciled away");
        let fp2: Option<i64> =
            sqlx::query_scalar("SELECT event_count FROM issues WHERE fingerprint = 'fp2'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(fp2, Some(1), "other project's issue survives");
    }

    // Deleting an issue whose events span more than one chunk removes all its events and the issue, leaving other projects untouched.
    #[tokio::test]
    async fn bulk_delete_issues_events_span_multiple_chunks() {
        let pool = open_test_db().await;
        for i in 0..5 {
            insert_test_event(
                &pool,
                &format!("i{i}"),
                1,
                100 + i,
                Some("fp1"),
                Some("error"),
                Some("A"),
            )
            .await;
        }
        insert_test_event(&pool, "keep", 2, 100, Some("fp2"), Some("error"), Some("B")).await;
        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("A"),
            Some("error"),
            100,
            104,
            5,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "fp2",
            2,
            Some("B"),
            Some("error"),
            100,
            100,
            1,
            "unresolved",
        )
        .await;

        // chunk_limit 2 over 5 events forces three chunks.
        let deleted = bulk_delete_issues_chunked(
            &pool,
            Some(&["fp1".to_string()]),
            None,
            1,
            None,
            i64::MAX,
            2,
        )
        .await
        .unwrap();
        assert_eq!(deleted, 1, "one issue deleted");

        let p1: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE project_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(p1, 0, "all fp1 events gone");

        let remaining: i64 = sqlx::query("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining, 1, "other project's event survives");

        let issues: i64 = sqlx::query("SELECT COUNT(*) FROM issues WHERE fingerprint = 'fp2'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(issues, 1, "other project's issue survives");
    }

    #[tokio::test]
    async fn bulk_delete_empty_ids() {
        let pool = open_test_db().await;
        let deleted = bulk_delete_events(&pool, Some(&[]), None, None, None, i64::MAX)
            .await
            .unwrap();
        assert_eq!(deleted, 0);
    }

    // Security: supplied event_ids must not reach across orgs.
    #[tokio::test]
    async fn bulk_delete_events_org_scope_ids_cannot_cross_org() {
        let pool = open_test_db().await;
        let org_a = insert_test_org(&pool, "bulk-sec-org-a").await;
        let org_b = insert_test_org(&pool, "bulk-sec-org-b").await;
        insert_test_project(&pool, 901, org_a).await;
        insert_test_project(&pool, 902, org_b).await;

        // e1 belongs to org_a/project 901; e2 belongs to org_b/project 902.
        insert_test_event(&pool, "sec-e1", 901, 100, None, Some("error"), Some("A")).await;
        insert_test_event(&pool, "sec-e2", 902, 200, None, Some("error"), Some("B")).await;

        // Scoped to org_a but supplying org_b's event id.
        let deleted = bulk_delete_events(
            &pool,
            Some(&["sec-e2".to_string()]),
            None,
            None,
            Some(&[org_a]),
            i64::MAX,
        )
        .await
        .unwrap();
        assert_eq!(deleted, 0, "cross-org id must not delete");

        let count: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE event_id = 'sec-e2'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 1, "org_b event must survive");
    }

    // Security: filter-path must not reach across orgs.
    #[tokio::test]
    async fn bulk_delete_events_org_scope_filter_cannot_cross_org() {
        let pool = open_test_db().await;
        let org_a = insert_test_org(&pool, "bulk-sec-filter-org-a").await;
        let org_b = insert_test_org(&pool, "bulk-sec-filter-org-b").await;
        insert_test_project(&pool, 911, org_a).await;
        insert_test_project(&pool, 912, org_b).await;

        insert_test_event(&pool, "sf-e1", 911, 100, None, Some("error"), Some("A")).await;
        insert_test_event(&pool, "sf-e2", 912, 200, None, Some("error"), Some("B")).await;

        // All-matching delete scoped to org_a; org_b event must survive.
        let filter = EventFilter {
            level: Some("error".to_string()),
            ..Default::default()
        };
        let deleted =
            bulk_delete_events(&pool, None, Some(&filter), None, Some(&[org_a]), i64::MAX)
                .await
                .unwrap();
        assert_eq!(deleted, 1, "only org_a event deleted");

        let count: i64 = sqlx::query("SELECT COUNT(*) FROM events WHERE event_id = 'sf-e2'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 1, "org_b event must survive");
    }

    #[tokio::test]
    async fn bulk_delete_events_without_orgs_deletes_nothing() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, None, Some("error"), Some("A")).await;
        let ids = ["e1".to_string()];
        let filter = EventFilter {
            level: Some("error".to_string()),
            ..Default::default()
        };

        for (ids, filter) in [(Some(&ids[..]), None), (None, Some(&filter))] {
            let deleted = bulk_delete_events(&pool, ids, filter, None, Some(&[]), i64::MAX)
                .await
                .unwrap();
            assert_eq!(deleted, 0);
        }
        assert_eq!(count_rows(&pool, "events").await, 1);
        assert!(any_event_outside_scope(&pool, &ids, None, Some(&[]))
            .await
            .unwrap());
    }

    // Security: supplied fingerprints must not reach across projects.
    #[tokio::test]
    async fn bulk_delete_issues_project_scope_ids_cannot_cross_project() {
        let pool = open_test_db().await;

        // Project 801: own issue with fp "sec-fp-a".
        // Project 802: foreign issue with fp "sec-fp-b".
        insert_test_issue(
            &pool,
            "sec-fp-a",
            801,
            Some("A"),
            Some("error"),
            1,
            1,
            1,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "sec-fp-b",
            802,
            Some("B"),
            Some("error"),
            1,
            1,
            1,
            "unresolved",
        )
        .await;

        // Try to delete project 802's fingerprint while scoped to project 801.
        let deleted = bulk_delete_issues(
            &pool,
            Some(&["sec-fp-b".to_string()]),
            None,
            801,
            None,
            i64::MAX,
        )
        .await
        .unwrap();
        assert_eq!(deleted, 0, "cross-project fingerprint must not delete");

        let count: i64 = sqlx::query("SELECT COUNT(*) FROM issues WHERE fingerprint = 'sec-fp-b'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 1, "project 802 issue must survive");
    }

    // Security: supplied fingerprints must not update status across projects.
    #[tokio::test]
    async fn bulk_update_issue_status_project_scope_ids_cannot_cross_project() {
        let pool = open_test_db().await;

        insert_test_issue(
            &pool,
            "upd-fp-b",
            802,
            Some("B"),
            Some("error"),
            1,
            1,
            1,
            "unresolved",
        )
        .await;

        // Attempt to resolve project 802's issue while scoped to project 801.
        let updated = bulk_update_issue_status(
            &pool,
            Some(&["upd-fp-b".to_string()]),
            None,
            801,
            None,
            IssueStatus::Resolved,
        )
        .await
        .unwrap();
        assert_eq!(
            updated, 0,
            "cross-project fingerprint must not update status"
        );

        let status: String =
            sqlx::query("SELECT status FROM issues WHERE fingerprint = 'upd-fp-b'")
                .fetch_one(&pool)
                .await
                .unwrap()
                .get(0);
        assert_eq!(
            status, "unresolved",
            "project 802 issue status must not change"
        );
    }

    #[tokio::test]
    async fn a_delete_over_one_chunk_pauses() {
        let pool = open_test_db().await;
        let error_events = EventFilter {
            project_id: Some(1),
            ..Default::default()
        };

        bulk_insert_error_events(&pool, OVER_ONE_CHUNK, 100, "fp-bulk").await;
        let start = std::time::Instant::now();
        let deleted = bulk_delete_events(&pool, None, Some(&error_events), None, None, i64::MAX)
            .await
            .unwrap();
        assert_eq!(deleted as i64, OVER_ONE_CHUNK);
        assert!(start.elapsed().as_millis() >= 100, "events");

        bulk_insert_error_events(&pool, OVER_ONE_CHUNK, 100, "fp-bulk").await;
        insert_bulk_issue(&pool, OVER_ONE_CHUNK).await;
        let start = std::time::Instant::now();
        bulk_delete_issues(
            &pool,
            Some(&["fp-bulk".to_string()]),
            None,
            1,
            None,
            i64::MAX,
        )
        .await
        .unwrap();
        assert_eq!(count_rows(&pool, "events").await, 0);
        assert!(start.elapsed().as_millis() >= 100, "issues");
    }

    async fn insert_bulk_issue(pool: &DbPool, event_count: i64) {
        insert_test_issue(
            pool,
            "fp-bulk",
            1,
            None,
            Some("error"),
            100,
            100,
            event_count,
            "unresolved",
        )
        .await;
    }

    #[tokio::test]
    async fn filter_delete_ignores_events_received_after_it_started() {
        let pool = open_test_db().await;
        let later = chrono::Utc::now().timestamp() + 3600;
        let events = EventFilter {
            project_id: Some(1),
            ..Default::default()
        };
        let issues = IssueFilter::default();

        for by_issue in [false, true] {
            insert_test_event(&pool, "late", 1, later, Some("fp-bulk"), None, None).await;
            insert_bulk_issue(&pool, 2).await;
            sqlx::query(sql!("UPDATE issues SET user_hll = ?1"))
                .bind(vec![1u8])
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count)
                 VALUES (1, 'fp-bulk', 'browser', 'x', 2)",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, fingerprint)
                 VALUES ('just-stored', 'event', 1, 'testkey', 100, 'fp-bulk')",
            )
            .execute(&pool)
            .await
            .unwrap();

            let started = delete_cutoff(&pool).await.unwrap();
            if by_issue {
                let deleted = bulk_delete_issues(&pool, None, Some(&issues), 1, None, started)
                    .await
                    .unwrap();
                assert_eq!(deleted, 0, "an issue that still has events stays");
            } else {
                bulk_delete_events(&pool, None, Some(&events), None, None, started)
                    .await
                    .unwrap();
            }

            let left: Vec<String> = sqlx::query_scalar("SELECT event_id FROM events")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(left, ["late"], "by issue: {by_issue}");
            let (count, first_seen, users): (i64, i64, Option<Vec<u8>>) =
                sqlx::query_as("SELECT event_count, first_seen, user_hll FROM issues")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(count, 1, "by issue: {by_issue}");
            let tags = count_rows(&pool, "issue_tag_values").await;
            if by_issue {
                assert_eq!((first_seen, users, tags), (later, None, 0));
            } else {
                assert_eq!((first_seen, users.is_some(), tags), (100, true, 1));
            }

            for table in ["event_payloads", "events", "issues", "issue_tag_values"] {
                sqlx::query(crate::db::dyn_sql(&format!("DELETE FROM {table}")))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
    }
}
