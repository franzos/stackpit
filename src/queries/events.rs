use anyhow::{Context, Result};
use sqlx::Row;

use crate::db::sql;
use crate::db::DbRowExt;

use super::types::{
    EventDetail, EventFilter, EventSummary, IssueFilter, Page, PagedResult, TagFacet,
    TagFacetValue, TailEvent,
};

/// Closed set of allowed ORDER BY clauses, so the value reaching
/// `QueryBuilder::push` is provably a `&'static str` chosen here.
enum EventSort {
    ProjectId,
    Level,
    Platform,
    Timestamp,
}

impl EventSort {
    fn parse(sort: Option<&str>) -> Self {
        match sort {
            Some("project_id") => Self::ProjectId,
            Some("level") => Self::Level,
            Some("platform") => Self::Platform,
            _ => Self::Timestamp,
        }
    }

    fn as_sql_ident(&self) -> &'static str {
        match self {
            Self::ProjectId => "events.project_id DESC, events.timestamp DESC",
            Self::Level => "events.level ASC, events.timestamp DESC, events.event_id",
            Self::Platform => "events.platform ASC, events.timestamp DESC, events.event_id",
            Self::Timestamp => "events.timestamp DESC",
        }
    }
}

/// Append event filter conditions and their binds to an in-progress QueryBuilder.
/// Caller must have already pushed the base query (e.g. `SELECT ... FROM events`).
/// If any filters are active, a `WHERE` keyword is emitted first.
pub(super) fn push_event_filter_conditions(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    filter: &EventFilter,
    org_ids: Option<&[i64]>,
) {
    let mut has_where = false;
    let mut push_conjunction = |qb: &mut sqlx::QueryBuilder<crate::db::Db>| {
        if has_where {
            qb.push(" AND ");
        } else {
            qb.push(" WHERE ");
            has_where = true;
        }
    };

    if let Some(ref level) = filter.level {
        push_conjunction(qb);
        qb.push("events.level = ");
        qb.push_bind(level.as_str());
    }
    if let Some(project_id) = filter.project_id {
        push_conjunction(qb);
        qb.push("events.project_id = ");
        qb.push_bind(project_id as i64);
    }
    if let Some(ref query) = filter.query {
        push_conjunction(qb);
        // A pasted trace id is still a search term, so it widens the predicate
        // rather than replacing it; anything else never looks like one.
        let as_trace = super::trace_id_candidate(query);
        if as_trace.is_some() {
            qb.push("(");
        }
        qb.push("events.title");
        qb.push(super::LIKE_CI);
        qb.push_bind(super::like_contains(query));
        qb.push(" ESCAPE '\\'");
        if let Some(ref trace_id) = as_trace {
            qb.push(" OR ");
            super::push_trace_id_predicate(qb, "events.trace_id", trace_id);
            qb.push(")");
        }
    }
    if let Some(ref trace_id) = filter.trace_id {
        push_conjunction(qb);
        super::push_trace_id_predicate(qb, "events.trace_id", trace_id);
    }
    if let Some(ref item_type) = filter.item_type {
        push_conjunction(qb);
        qb.push("events.item_type = ");
        qb.push_bind(item_type.as_str());
    }
    if let Some(ref slug) = filter.monitor_slug {
        push_conjunction(qb);
        qb.push("events.monitor_slug = ");
        qb.push_bind(slug.as_str());
    }
    if let Some(since_ts) = filter.since_ts {
        push_conjunction(qb);
        qb.push("events.timestamp >= ");
        qb.push_bind(since_ts);
    }
    if let Some(ids) = org_ids {
        push_conjunction(qb);
        super::push_org_scope_predicate(qb, "events.project_id", ids);
    }
}

/// List events across all projects -- filters and pagination are optional.
/// Pass `org_id = Some(id)` to scope to that org; `None` returns all (superuser).
pub async fn list_all_events(
    pool: &crate::db::DbPool,
    filter: &EventFilter,
    page: &Page,
    org_id: Option<i64>,
) -> Result<PagedResult<EventSummary>> {
    let one: Option<Vec<i64>> = org_id.map(|id| vec![id]);
    list_all_events_inner(pool, filter, page, one.as_deref()).await
}

/// List events across every org the caller belongs to. An empty list entitles
/// the caller to nothing, which is not the same as the superuser's "all orgs".
pub async fn list_all_events_for_orgs(
    pool: &crate::db::DbPool,
    filter: &EventFilter,
    page: &Page,
    org_ids: Vec<i64>,
) -> Result<PagedResult<EventSummary>> {
    let ids = super::canonical_org_ids(org_ids);
    list_all_events_inner(pool, filter, page, Some(&ids)).await
}

async fn list_all_events_inner(
    pool: &crate::db::DbPool,
    filter: &EventFilter,
    page: &Page,
    org_ids: Option<&[i64]>,
) -> Result<PagedResult<EventSummary>> {
    use sqlx::QueryBuilder;

    // `IN ()` is not valid SQL on either backend, so an empty scope has to
    // short-circuit rather than fall through to an unscoped query.
    if org_ids.is_some_and(<[i64]>::is_empty) {
        return Ok(PagedResult::from_page(Vec::new(), 0, page));
    }

    let mut count_qb: QueryBuilder<crate::db::Db> =
        QueryBuilder::new("SELECT COUNT(*) FROM events");
    push_event_filter_conditions(&mut count_qb, filter, org_ids);

    let total: i64 = count_qb.build_query_scalar().fetch_one(pool).await?;

    let mut select_qb: QueryBuilder<crate::db::Db> = QueryBuilder::new("");
    push_all_events_page(&mut select_qb, filter, page, org_ids);

    let rows = select_qb.build().fetch_all(pool).await?;
    let items: Vec<EventSummary> = rows
        .iter()
        .map(map_event_summary)
        .collect::<Result<Vec<_>>>()?;

    Ok(PagedResult::from_page(items, total, page))
}

/// Push the firehose page query onto `qb`.
fn push_all_events_page(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    filter: &EventFilter,
    page: &Page,
    org_ids: Option<&[i64]>,
) {
    // Join projects so the firehose shows names instead of bare numeric ids.
    qb.push(
        "SELECT events.event_id, events.item_type, events.project_id, p.name AS project_name, \
         events.fingerprint, events.timestamp, events.level, events.title, events.platform, \
         events.release, events.environment, events.trace_id \
         FROM events LEFT JOIN projects p ON p.project_id = events.project_id",
    );
    push_event_filter_conditions(qb, filter, org_ids);
    qb.push(" ORDER BY ");
    qb.push(EventSort::parse(filter.sort.as_deref()).as_sql_ident());
    qb.push(" LIMIT ");
    qb.push_bind(page.limit as i64);
    qb.push(" OFFSET ");
    qb.push_bind(page.offset as i64);
}

/// Resolve a full or partial trace id to the project and trace it belongs to.
/// `None` when nothing matches, and also when a prefix spans more than one
/// trace: a lookup that could land on either is not a lookup.
///
/// `project_id` narrows to one project; `org_ids` is the same scope the event
/// list uses, so a lookup can never point at a project the caller cannot open.
pub async fn resolve_trace_id(
    pool: &crate::db::DbPool,
    trace_id: &str,
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
) -> Result<Option<(u64, String)>> {
    use sqlx::QueryBuilder;

    if org_ids.is_some_and(<[i64]>::is_empty) {
        return Ok(None);
    }

    let mut qb: QueryBuilder<crate::db::Db> = QueryBuilder::new("");
    push_trace_lookup(&mut qb, trace_id, project_id, org_ids);

    let rows = qb.build().fetch_all(pool).await?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let Some(resolved) = row.get_opt_string("trace_id") else {
        return Ok(None);
    };
    Ok(Some((row.get_u64("project_id"), resolved)))
}

/// Grouped by trace, not by (trace, project): a distributed trace lives in
/// several projects at once, and landing on the lowest-numbered one is a
/// lookup. Only a prefix matching two *traces* is ambiguous.
fn push_trace_lookup(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    trace_id: &str,
    project_id: Option<u64>,
    org_ids: Option<&[i64]>,
) {
    qb.push("SELECT events.trace_id, MIN(events.project_id) AS project_id FROM events WHERE ");
    super::push_trace_id_predicate(qb, "events.trace_id", trace_id);
    if let Some(pid) = project_id {
        qb.push(" AND events.project_id = ");
        qb.push_bind(pid as i64);
    }
    if let Some(ids) = org_ids {
        qb.push(" AND ");
        super::push_org_scope_predicate(qb, "events.project_id", ids);
    }
    qb.push(" GROUP BY events.trace_id LIMIT 2");
}

const PROJECT_EVENTS_SQL: &str = "SELECT event_id, item_type, project_id, fingerprint, timestamp, level, title, platform, release, environment, trace_id \
     FROM events WHERE project_id = ?1 \
     ORDER BY timestamp DESC \
     LIMIT ?2 OFFSET ?3";

/// Events of a project, every item type.
pub async fn count_events(pool: &crate::db::DbPool, project_id: u64) -> Result<i64> {
    Ok(
        sqlx::query_scalar(sql!("SELECT COUNT(*) FROM events WHERE project_id = ?1"))
            .bind(project_id as i64)
            .fetch_one(pool)
            .await?,
    )
}

/// List events for a single project, paginated; `all_time_total` comes from [`count_events`].
pub async fn list_events(
    pool: &crate::db::DbPool,
    project_id: u64,
    page: &Page,
    all_time_total: i64,
) -> Result<PagedResult<EventSummary>> {
    let rows = sqlx::query(crate::db::dyn_sql(PROJECT_EVENTS_SQL))
        .bind(project_id as i64)
        .bind(page.limit as i64)
        .bind(page.offset as i64)
        .fetch_all(pool)
        .await?;

    let items: Vec<EventSummary> = rows
        .iter()
        .map(map_event_summary)
        .collect::<Result<Vec<_>>>()?;

    Ok(PagedResult::from_page(items, all_time_total, page))
}

/// All events for a given issue, paginated. The total is the issue row's
/// `event_count`, which the writer maintains and every delete path recomputes;
/// it can trail the live table by one aggregation flush.
pub async fn list_events_for_issue(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
    page: &Page,
) -> Result<PagedResult<EventSummary>> {
    let total: i64 = sqlx::query(sql!(
        "SELECT event_count FROM issues WHERE project_id = ?1 AND fingerprint = ?2"
    ))
    .bind(project_id as i64)
    .bind(fingerprint)
    .fetch_optional(pool)
    .await?
    .map(|r| r.get::<i64, _>(0))
    .unwrap_or(0);

    let rows = sqlx::query(sql!(
        "SELECT event_id, item_type, project_id, fingerprint, timestamp, level, title, platform, release, environment, trace_id
         FROM events WHERE project_id = ?1 AND fingerprint = ?2
         ORDER BY timestamp DESC
         LIMIT ?3 OFFSET ?4"
    ))
    .bind(project_id as i64)
    .bind(fingerprint)
    .bind(page.limit as i64)
    .bind(page.offset as i64)
    .fetch_all(pool)
    .await?;

    let items: Vec<EventSummary> = rows
        .iter()
        .map(map_event_summary)
        .collect::<Result<Vec<_>>>()?;

    Ok(PagedResult::from_page(items, total, page))
}

/// Binds `?1` window start, `?2` project id, `?3` fingerprint.
pub(super) const ISSUE_HISTOGRAM_SQL: &str =
    "SELECT CAST((timestamp - ?1) / 86400 AS BIGINT) AS bucket, COUNT(*) \
     FROM events \
     WHERE project_id = ?2 AND fingerprint = ?3 AND timestamp >= ?1 \
     GROUP BY bucket \
     ORDER BY bucket";

/// Bucket event counts by day for an issue's histogram.
/// Returns (date_label, count) pairs in chronological order.
pub async fn event_histogram(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
    days: u32,
) -> Result<Vec<(String, f32)>> {
    let now = chrono::Utc::now();
    let start = histogram_start(now, 86_400, days as usize);
    let start_ts = start.timestamp();

    let rows = sqlx::query(crate::db::dyn_sql(ISSUE_HISTOGRAM_SQL))
        .bind(start_ts)
        .bind(project_id as i64)
        .bind(fingerprint)
        .fetch_all(pool)
        .await?;

    let mut counts = std::collections::HashMap::new();
    for row in &rows {
        let bucket: i64 = row.get(0);
        let count: i64 = row.get(1);
        counts.insert(bucket, count as f32);
    }

    let mut buckets = Vec::with_capacity(days as usize);
    for i in 0..days as i64 {
        let day = start + chrono::Duration::days(i);
        let label = day.format("%b %d").to_string();
        let count = counts.get(&i).copied().unwrap_or(0.0);
        buckets.push((label, count));
    }

    Ok(buckets)
}

/// Start instant of the first histogram bucket.
///
/// Daily and weekly buckets floor to UTC midnight (to the start of the ISO week for
/// weekly), the same anchoring release health uses. Anchored to raw `now` instead,
/// the final bucket spans e.g. `[Aug 09 23:23, Aug 10 23:23)` — it holds today's
/// events but carries yesterday's label. Sub-day periods are genuinely rolling
/// windows and stay anchored to `now`.
///
/// `now` is an argument rather than read inline so the boundary is testable at a
/// fixed clock instead of only when CI happens to run near midnight.
fn histogram_start(
    now: chrono::DateTime<chrono::Utc>,
    bucket_secs: i64,
    bucket_count: usize,
) -> chrono::DateTime<chrono::Utc> {
    use chrono::{Datelike, Duration, NaiveTime};

    let span = Duration::seconds(bucket_secs * bucket_count as i64);
    if bucket_secs < 86400 {
        return now - span;
    }

    let day = now.date_naive();
    let anchor = if bucket_secs >= 86400 * 7 {
        day - Duration::days(day.weekday().num_days_from_monday() as i64)
    } else {
        day
    };
    // The current day/week is the last full bucket, so the window ends where it ends.
    let end = anchor.and_time(NaiveTime::MIN).and_utc() + Duration::seconds(bucket_secs);
    end - span
}

/// Bucket event counts for a project's issue list histogram, narrowed by the same
/// filter as the list underneath it so chart and table always agree.
/// Adapts bucket size to the period: hourly for <=24h, daily otherwise.
pub async fn project_event_histogram(
    pool: &crate::db::DbPool,
    project_id: u64,
    filter: &IssueFilter,
    period: &str,
) -> Result<Vec<(String, f32)>> {
    use sqlx::QueryBuilder;

    let now = chrono::Utc::now();

    let (bucket_secs, bucket_count, fmt) = match period {
        "1h" => (300i64, 12usize, "%H:%M"), // 5-min buckets
        "24h" => (3600, 24, "%H:%M"),       // hourly
        "7d" => (86400, 7, "%b %d"),
        "14d" => (86400, 14, "%b %d"),
        "30d" => (86400, 30, "%b %d"),
        "90d" => (86400, 90, "%b %d"),
        "365d" => (86400 * 7, 52, "%b %d"), // weekly buckets
        _ => return Ok(Vec::new()),         // "all time": skip chart
    };

    let start = histogram_start(now, bucket_secs, bucket_count);
    let start_ts = start.timestamp();

    let mut qb: QueryBuilder<crate::db::Db> = QueryBuilder::new("");
    push_project_histogram(&mut qb, project_id, filter, bucket_secs, start_ts);

    let rows = qb.build().fetch_all(pool).await?;

    let mut counts = std::collections::HashMap::new();
    for row in &rows {
        let bucket: i64 = row.get(0);
        let count: i64 = row.get(1);
        counts.insert(bucket, count as f32);
    }

    let mut buckets = Vec::with_capacity(bucket_count);
    for i in 0..bucket_count as i64 {
        let t = start + chrono::Duration::seconds(bucket_secs * i);
        let label = t.format(fmt).to_string();
        let count = counts.get(&i).copied().unwrap_or(0.0);
        buckets.push((label, count));
    }

    Ok(buckets)
}

fn push_project_histogram(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    project_id: u64,
    filter: &IssueFilter,
    bucket_secs: i64,
    start_ts: i64,
) {
    // bucket_secs is a server-computed integer, safe to inline; everything
    // caller-influenced is bound.
    qb.push("SELECT CAST((timestamp - ");
    qb.push_bind(start_ts);
    qb.push(format!(
        ") / {bucket_secs} AS BIGINT) AS bucket, COUNT(*) FROM events WHERE project_id = "
    ));
    qb.push_bind(project_id as i64);
    qb.push(" AND timestamp >= ");
    qb.push_bind(start_ts);
    push_issue_filter_on_events(qb, project_id, filter);
    qb.push(" GROUP BY bucket ORDER BY bucket");
}

/// Translate an [`IssueFilter`] onto the `events` table for the histogram.
/// `level`, `title` and `release` live on the event row itself; `status` and the
/// tag facet only exist per issue, so they go through the fingerprint. `item_type`
/// joins them there: `idx_events_fingerprint` does not carry it.
fn push_issue_filter_on_events(
    qb: &mut sqlx::QueryBuilder<crate::db::Db>,
    project_id: u64,
    filter: &IssueFilter,
) {
    if filter.status.is_some() || filter.tag.is_some() {
        qb.push(" AND fingerprint IN (SELECT fingerprint FROM issues WHERE project_id = ");
        qb.push_bind(project_id as i64);
        if let Some(ref status) = filter.status {
            qb.push(" AND status = ");
            qb.push_bind(status.as_str());
        }
        if let Some(ref item_type) = filter.item_type {
            qb.push(" AND item_type = ");
            qb.push_bind(item_type.as_str());
        }
        qb.push(")");
    } else if let Some(ref item_type) = filter.item_type {
        qb.push(" AND item_type = ");
        qb.push_bind(item_type.as_str());
    }
    if let Some((ref key, ref value)) = filter.tag {
        super::issues::push_tag_value_filter(qb, project_id, key, value);
    }
    if let Some(ref level) = filter.level {
        qb.push(" AND level = ");
        qb.push_bind(level.as_str());
    }
    if let Some(ref query) = filter.query {
        qb.push(" AND title");
        qb.push(super::LIKE_CI);
        qb.push_bind(super::like_contains(query));
        qb.push(" ESCAPE '\\'");
    }
    if let Some(ref release) = filter.release {
        qb.push(" AND release = ");
        qb.push_bind(release.as_str());
    }
    if let Some(ref environment) = filter.environment {
        qb.push(" AND environment = ");
        qb.push_bind(environment.as_str());
    }
}

pub(crate) const ENVIRONMENTS_SQL: &str = "SELECT DISTINCT tag_value FROM issue_tag_values \
     WHERE project_id = ?1 AND tag_key = 'environment' \
     ORDER BY tag_value \
     LIMIT 50";

/// Distinct environments on a project's issues, for the issue-stream filter dropdown.
pub async fn list_environments_for_project(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<String>> {
    let rows = sqlx::query(crate::db::dyn_sql(ENVIRONMENTS_SQL))
        .bind(project_id as i64)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .map(|row| row.get::<String, _>(0))
        .collect())
}

const LATEST_ISSUE_EVENT_SQL: &str = "SELECT event_id, item_type, project_id, fingerprint, timestamp, level, title, platform, release, environment, server_name, transaction_name, sdk_name, sdk_version, received_at, payload \
     FROM events JOIN event_payloads USING (event_id) \
     WHERE project_id = ?1 AND fingerprint = ?2 \
     ORDER BY timestamp DESC \
     LIMIT 1";

/// Grab the most recent event for an issue.
pub async fn get_latest_event_for_issue(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
) -> Result<Option<EventDetail>> {
    let row = sqlx::query(crate::db::dyn_sql(LATEST_ISSUE_EVENT_SQL))
        .bind(project_id as i64)
        .bind(fingerprint)
        .fetch_optional(pool)
        .await?;

    match row {
        Some(row) => {
            let (detail, blob) = map_event_detail_row(&row)?;
            let payload = decompress_payload(&blob)?;
            Ok(Some(EventDetail { payload, ..detail }))
        }
        None => Ok(None),
    }
}

const EVENT_DETAIL_SQL: &str = "SELECT event_id, item_type, project_id, fingerprint, timestamp, level, title, platform, release, environment, server_name, transaction_name, sdk_name, sdk_version, received_at, payload \
     FROM events JOIN event_payloads USING (event_id) WHERE event_id = ?1";

/// Full event detail by ID -- decompresses the zstd payload and parses it as JSON.
pub async fn get_event_detail(
    pool: &crate::db::DbPool,
    event_id: &str,
) -> Result<Option<EventDetail>> {
    let row = sqlx::query(crate::db::dyn_sql(EVENT_DETAIL_SQL))
        .bind(event_id)
        .fetch_optional(pool)
        .await?;

    match row {
        Some(row) => {
            let (detail, blob) = map_event_detail_row(&row)?;
            let payload = decompress_payload(&blob)?;
            Ok(Some(EventDetail { payload, ..detail }))
        }
        None => Ok(None),
    }
}

const TAIL_EVENTS_SQL: &str = "SELECT item_type, project_id, timestamp, level, title, received_at \
     FROM events WHERE received_at > ?1 ORDER BY received_at ASC LIMIT 1000";

/// Tail events newer than a given `received_at` timestamp, chronological order.
pub async fn tail_events(
    pool: &crate::db::DbPool,
    after_received_at: i64,
) -> Result<Vec<TailEvent>> {
    let rows = sqlx::query(crate::db::dyn_sql(TAIL_EVENTS_SQL))
        .bind(after_received_at)
        .fetch_all(pool)
        .await?;

    rows.iter()
        .map(|row| {
            Ok(TailEvent {
                item_type: row.get::<String, _>("item_type"),
                project_id: row.get_u64("project_id"),
                timestamp: row.get::<i64, _>("timestamp"),
                level: row.get_opt_string("level"),
                title: row.get_opt_string("title"),
                received_at: row.get::<i64, _>("received_at"),
            })
        })
        .collect()
}

const TAG_TOTALS_SQL: &str = "SELECT tag_key, CAST(SUM(count) AS BIGINT) AS total \
     FROM issue_tag_values \
     WHERE project_id = ?1 AND fingerprint = ?2 \
     GROUP BY tag_key ORDER BY tag_key LIMIT 200";

const TAG_TOP_VALUES_SQL: &str = "SELECT tag_value, count FROM issue_tag_values \
     WHERE project_id = ?1 AND fingerprint = ?2 AND tag_key = ?3 \
     ORDER BY count DESC LIMIT 5";

/// Tag facets for an issue: up to 200 keys, each with its total and top 5 values.
pub async fn get_tag_facets(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
) -> Result<Vec<TagFacet>> {
    let mut conn = pool.acquire().await?;
    let totals = sqlx::query(crate::db::dyn_sql(TAG_TOTALS_SQL))
        .bind(project_id as i64)
        .bind(fingerprint)
        .fetch_all(&mut *conn)
        .await?;

    // One query per key: a correlated subquery reads every value of the key on Postgres.
    let mut facets = Vec::with_capacity(totals.len());
    for row in totals {
        let key: String = row.get("tag_key");
        let total: i64 = row.get("total");
        let top_values = sqlx::query(crate::db::dyn_sql(TAG_TOP_VALUES_SQL))
            .bind(project_id as i64)
            .bind(fingerprint)
            .bind(&key)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|row| TagFacetValue {
                value: row.get("tag_value"),
                count: row.get::<i64, _>("count") as u64,
            })
            .collect();
        facets.push(TagFacet {
            key,
            top_values,
            total_count: total as u64,
        });
    }

    Ok(facets)
}

/// Max decompressed payload size (16 MB) -- prevents decompression bombs
const MAX_DECOMPRESSED_SIZE: u64 = 16 * 1024 * 1024;

/// Decompress a zstd blob and parse it as JSON.
///
/// Falls back to parsing the raw bytes as JSON if zstd decompression fails,
/// since payloads may be stored uncompressed when compression fails on the
/// write path.
pub(crate) fn decompress_payload(blob: &[u8]) -> Result<serde_json::Value> {
    if let Ok(mut decoder) = zstd::Decoder::new(blob) {
        let mut decompressed = Vec::new();
        if std::io::Read::read_to_end(
            &mut std::io::Read::take(&mut decoder, MAX_DECOMPRESSED_SIZE + 1),
            &mut decompressed,
        )
        .is_ok()
        {
            if decompressed.len() as u64 > MAX_DECOMPRESSED_SIZE {
                anyhow::bail!("decompressed payload exceeds {MAX_DECOMPRESSED_SIZE} byte limit");
            }
            let value: serde_json::Value = serde_json::from_slice(&decompressed)
                .context("Failed to parse decompressed payload as JSON")?;
            return Ok(value);
        }
    }

    // Payload wasn't zstd-compressed -- try parsing the raw bytes as JSON
    let value: serde_json::Value =
        serde_json::from_slice(blob).context("Payload is neither valid zstd nor valid JSON")?;
    Ok(value)
}

fn map_event_summary(row: &crate::db::DbRow) -> Result<EventSummary> {
    let item_type_str: String = row.get("item_type");
    Ok(EventSummary {
        event_id: row.get("event_id"),
        item_type: item_type_str.parse().unwrap_or_default(),
        project_id: row.get_u64("project_id"),
        project_name: row.try_get("project_name").ok().flatten(),
        fingerprint: row.get("fingerprint"),
        timestamp: row.get("timestamp"),
        level: row.get("level"),
        title: row.get("title"),
        platform: row.get("platform"),
        release: row.get("release"),
        environment: row.get("environment"),
        trace_id: row.get_opt_string("trace_id"),
    })
}

/// Maps a row to EventDetail but keeps the raw blob separate -- the caller
/// handles decompression. Payload field is a placeholder null until then.
fn map_event_detail_row(row: &crate::db::DbRow) -> Result<(EventDetail, Vec<u8>)> {
    let blob: Vec<u8> = row.get("payload");
    let item_type_str: String = row.get("item_type");
    Ok((
        EventDetail {
            event_id: row.get("event_id"),
            item_type: item_type_str.parse().unwrap_or_default(),
            project_id: row.get_u64("project_id"),
            fingerprint: row.get("fingerprint"),
            timestamp: row.get("timestamp"),
            level: row.get("level"),
            title: row.get("title"),
            platform: row.get("platform"),
            release: row.get("release"),
            environment: row.get("environment"),
            server_name: row.get("server_name"),
            transaction_name: row.get("transaction_name"),
            sdk_name: row.get("sdk_name"),
            sdk_version: row.get("sdk_version"),
            received_at: row.get("received_at"),
            payload: serde_json::Value::Null, // caller fills this in after decompression
        },
        blob,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;
    use crate::queries::test_helpers::*;
    use sqlx::Row;

    // The issue-list chart must move with the list filters, not just the period:
    // release, level and status each narrow the buckets.
    #[tokio::test]
    async fn project_event_histogram_applies_issue_filters() {
        let pool = open_test_db().await;
        let now = chrono::Utc::now().timestamp();

        for (event_id, fingerprint, level, release) in [
            ("e1", "fp-open", "error", "app@1.0"),
            ("e2", "fp-open", "warning", "app@1.0"),
            ("e3", "fp-done", "error", "app@2.0"),
        ] {
            sqlx::query(sql!(
                "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, level, title, release, received_at, fingerprint)
                 VALUES (?1, 'event', 1, 'testkey', ?2, ?3, 'Boom', ?4, ?2, ?5)"
            ))
            .bind(event_id)
            .bind(now - 60)
            .bind(level)
            .bind(release)
            .bind(fingerprint)
            .execute(&pool)
            .await
            .unwrap();
        }
        insert_test_issue(&pool, "fp-open", 1, None, None, now, now, 2, "unresolved").await;
        insert_test_issue(&pool, "fp-done", 1, None, None, now, now, 1, "resolved").await;

        let total = |buckets: Vec<(String, f32)>| buckets.iter().map(|(_, c)| c).sum::<f32>();
        let filter = |f: fn(&mut IssueFilter)| {
            let mut filter = IssueFilter {
                item_type: Some("event".to_string()),
                ..Default::default()
            };
            f(&mut filter);
            filter
        };

        let unfiltered = filter(|_| {});
        assert_eq!(
            total(
                project_event_histogram(&pool, 1, &unfiltered, "24h")
                    .await
                    .unwrap()
            ),
            3.0
        );

        let by_release = filter(|f| f.release = Some("app@1.0".to_string()));
        assert_eq!(
            total(
                project_event_histogram(&pool, 1, &by_release, "24h")
                    .await
                    .unwrap()
            ),
            2.0
        );

        let by_level = filter(|f| f.level = Some("error".to_string()));
        assert_eq!(
            total(
                project_event_histogram(&pool, 1, &by_level, "24h")
                    .await
                    .unwrap()
            ),
            2.0
        );

        let by_status = filter(|f| f.status = Some("resolved".to_string()));
        assert_eq!(
            total(
                project_event_histogram(&pool, 1, &by_status, "24h")
                    .await
                    .unwrap()
            ),
            1.0
        );

        sqlx::query(
            "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value)
             VALUES (1, 'fp-open', 'browser', 'Firefox')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let by_tag = filter(|f| f.tag = Some(("browser".to_string(), "Firefox".to_string())));
        assert_eq!(
            total(
                project_event_histogram(&pool, 1, &by_tag, "24h")
                    .await
                    .unwrap()
            ),
            2.0
        );
    }

    #[tokio::test]
    async fn histogram_by_status_or_tag_reads_the_fingerprint_index() {
        let pool = open_test_db().await;
        for insert in [
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 20000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, fingerprint)
             SELECT 'h-' || x, CASE x % 4 WHEN 0 THEN 'event' ELSE 'transaction' END,
                    1 + x % 3, 'testkey', 1000 + x, 1000 + x, CASE x % 4 WHEN 0 THEN 'fp-' || (x % 200) END
             FROM seq",
            "INSERT INTO issues (fingerprint, project_id, first_seen, last_seen, event_count, status, item_type)
             SELECT fingerprint, project_id, MIN(timestamp), MAX(timestamp), COUNT(*),
                    CASE WHEN fingerprint < 'fp-2' THEN 'resolved' ELSE 'unresolved' END, 'event'
             FROM events WHERE fingerprint IS NOT NULL GROUP BY fingerprint, project_id",
            "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value)
             SELECT project_id, fingerprint, 'browser', CASE WHEN fingerprint < 'fp-3' THEN 'a' ELSE 'b' END
             FROM issues",
        ] {
            sqlx::query(insert).execute(&pool).await.unwrap();
        }

        #[cfg(feature = "sqlite")]
        let index = "USING COVERING INDEX idx_events_fingerprint";
        #[cfg(not(feature = "sqlite"))]
        let index = "idx_events_fingerprint";

        let by_status = IssueFilter {
            item_type: Some("event".to_string()),
            status: Some("resolved".to_string()),
            ..Default::default()
        };
        let by_tag = IssueFilter {
            item_type: Some("event".to_string()),
            tag: Some(("browser".to_string(), "a".to_string())),
            ..Default::default()
        };
        let mut tx = plan_tx(&pool, &["events", "issues", "issue_tag_values"]).await;
        for filter in [by_status, by_tag] {
            let plan = builder_plan(&mut *tx, |qb| {
                push_project_histogram(qb, 1, &filter, 3600, 1000)
            })
            .await;
            assert!(plan.iter().any(|d| d.contains(index)), "{plan:#?}");
        }
    }

    #[tokio::test]
    async fn count_events_is_per_project() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), None).await;
        insert_test_event(&pool, "e2", 1, 200, Some("fp1"), Some("error"), None).await;
        insert_test_event(&pool, "e3", 1, 300, Some("fp2"), Some("warning"), None).await;
        insert_test_event(&pool, "e4", 2, 150, Some("fp3"), Some("error"), None).await;

        for (project_id, count) in [(1, 3), (2, 1), (3, 0)] {
            assert_eq!(count_events(&pool, project_id).await.unwrap(), count);
        }
    }

    #[tokio::test]
    async fn list_events_empty() {
        let pool = open_test_db().await;
        let page = Page::new(None, None);
        let result = list_events(&pool, 1, &page, 0).await.unwrap();
        assert!(result.items.is_empty());
        assert_eq!(result.total, 0);
    }

    #[tokio::test]
    async fn list_events_total_is_the_callers_value() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), None).await;
        insert_test_event(&pool, "e2", 1, 200, Some("fp1"), Some("error"), None).await;

        let page = Page::new(None, None);
        let result = list_events(&pool, 1, &page, 777).await.unwrap();
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.total, 777);
    }

    #[tokio::test]
    async fn list_events_basic() {
        let pool = open_test_db().await;
        insert_test_event(
            &pool,
            "e1",
            1,
            100,
            Some("fp1"),
            Some("error"),
            Some("Error A"),
        )
        .await;
        insert_test_event(
            &pool,
            "e2",
            1,
            200,
            Some("fp1"),
            Some("error"),
            Some("Error B"),
        )
        .await;
        insert_test_event(
            &pool,
            "e3",
            2,
            150,
            Some("fp2"),
            Some("warning"),
            Some("Warn C"),
        )
        .await;

        let page = Page::new(None, None);
        let result = list_events(&pool, 1, &page, 2).await.unwrap();
        assert_eq!(result.total, 2);
        assert_eq!(result.items.len(), 2);
        // Newest first
        assert_eq!(result.items[0].event_id, "e2");
        assert_eq!(result.items[1].event_id, "e1");
    }

    #[tokio::test]
    async fn list_events_pagination() {
        let pool = open_test_db().await;
        for i in 0..10 {
            insert_test_event(
                &pool,
                &format!("e{i}"),
                1,
                100 + i,
                Some("fp1"),
                Some("error"),
                Some(&format!("Event {i}")),
            )
            .await;
        }

        // First page
        let page = Page::new(Some(0), Some(3));
        let result = list_events(&pool, 1, &page, 10).await.unwrap();
        assert_eq!(result.total, 10);
        assert_eq!(result.items.len(), 3);
        assert!(result.has_next());

        // Middle page
        let page = Page::new(Some(3), Some(3));
        let result = list_events(&pool, 1, &page, 10).await.unwrap();
        assert_eq!(result.items.len(), 3);
        assert!(result.has_next());
        assert!(result.has_prev());

        // Last partial page
        let page = Page::new(Some(9), Some(3));
        let result = list_events(&pool, 1, &page, 10).await.unwrap();
        assert_eq!(result.items.len(), 1);
        assert!(!result.has_next());
    }

    #[tokio::test]
    async fn list_events_for_issue_basic() {
        let pool = open_test_db().await;
        insert_test_event(
            &pool,
            "e1",
            1,
            100,
            Some("fp1"),
            Some("error"),
            Some("Error A"),
        )
        .await;
        insert_test_event(
            &pool,
            "e2",
            1,
            200,
            Some("fp1"),
            Some("error"),
            Some("Error A again"),
        )
        .await;
        insert_test_event(
            &pool,
            "e3",
            1,
            150,
            Some("fp2"),
            Some("error"),
            Some("Different issue"),
        )
        .await;

        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("Error A"),
            None,
            100,
            200,
            2,
            "unresolved",
        )
        .await;

        let page = Page::new(None, None);
        let result = list_events_for_issue(&pool, 1, "fp1", &page).await.unwrap();
        assert_eq!(result.total, 2);
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.items[0].event_id, "e2");
        assert_eq!(result.items[1].event_id, "e1");
    }

    // The total is the writer-maintained `issues.event_count`, not a live COUNT(*).
    #[tokio::test]
    async fn list_events_for_issue_total_comes_from_the_issue_row() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), None).await;
        insert_test_issue(&pool, "fp1", 1, None, None, 100, 100, 7, "unresolved").await;
        // Same fingerprint in another project must not leak into the total.
        insert_test_issue(&pool, "fp1", 2, None, None, 100, 100, 50, "unresolved").await;

        let result = list_events_for_issue(&pool, 1, "fp1", &Page::new(None, None))
            .await
            .unwrap();
        assert_eq!(result.total, 7);
        assert_eq!(result.items.len(), 1);
    }

    #[tokio::test]
    async fn list_events_for_issue_empty() {
        let pool = open_test_db().await;
        let page = Page::new(None, None);
        let result = list_events_for_issue(&pool, 1, "nonexistent", &page)
            .await
            .unwrap();
        assert!(result.items.is_empty());
        assert_eq!(result.total, 0);
    }

    #[tokio::test]
    async fn get_event_detail_found() {
        let pool = open_test_db().await;
        insert_test_event(
            &pool,
            "e1",
            1,
            100,
            Some("fp1"),
            Some("error"),
            Some("Error A"),
        )
        .await;

        let detail = get_event_detail(&pool, "e1").await.unwrap().unwrap();
        assert_eq!(detail.event_id, "e1");
        assert_eq!(detail.project_id, 1);
        assert_eq!(detail.level.as_deref(), Some("error"));
        assert_eq!(detail.title.as_deref(), Some("Error A"));
        assert_eq!(detail.platform.as_deref(), Some("rust"));
        assert_eq!(detail.release.as_deref(), Some("v1.0"));
        assert_eq!(detail.environment.as_deref(), Some("production"));
        assert_eq!(detail.server_name.as_deref(), Some("server1"));
        assert_eq!(detail.sdk_name.as_deref(), Some("sentry.rust"));
        assert_eq!(detail.sdk_version.as_deref(), Some("0.1.0"));
        assert_eq!(detail.fingerprint.as_deref(), Some("fp1"));
        // Payload should be valid JSON
        assert!(detail.payload.is_object());
        assert_eq!(detail.payload["event_id"], "e1");
    }

    #[tokio::test]
    async fn get_event_detail_not_found() {
        let pool = open_test_db().await;
        assert!(get_event_detail(&pool, "nonexistent")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn get_latest_event_for_issue_found() {
        let pool = open_test_db().await;
        insert_test_event(
            &pool,
            "e1",
            1,
            100,
            Some("fp1"),
            Some("error"),
            Some("Error A"),
        )
        .await;
        insert_test_event(
            &pool,
            "e2",
            1,
            200,
            Some("fp1"),
            Some("error"),
            Some("Error A later"),
        )
        .await;
        insert_test_event(
            &pool,
            "e3",
            1,
            300,
            Some("fp2"),
            Some("error"),
            Some("Different"),
        )
        .await;

        let latest = get_latest_event_for_issue(&pool, 1, "fp1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.event_id, "e2");
        assert_eq!(latest.timestamp, 200);
        assert!(latest.payload.is_object());
    }

    #[tokio::test]
    async fn get_latest_event_for_issue_not_found() {
        let pool = open_test_db().await;
        assert!(get_latest_event_for_issue(&pool, 1, "nonexistent")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn get_event_detail_bad_payload() {
        let pool = open_test_db().await;
        // Shove in a garbage payload to make sure decompression errors surface
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at)
             VALUES ('bad', 'event', 1, 'testkey', 100, 100)"
        ))
        .execute(&pool)
        .await
        .unwrap();
        insert_test_payload(&pool, "bad", &[0xDE, 0xAD, 0xBE, 0xEF]).await;

        let result = get_event_detail(&pool, "bad").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("neither valid zstd nor valid JSON"));
    }

    async fn insert_org(pool: &crate::db::DbPool, slug: &str) -> i64 {
        sqlx::query(sql!(
            "INSERT INTO organizations (slug, name) VALUES (?1, ?1)"
        ))
        .bind(slug)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sql!("SELECT org_id FROM organizations WHERE slug = ?1"))
            .bind(slug)
            .fetch_one(pool)
            .await
            .unwrap()
            .get("org_id")
    }

    async fn insert_project(pool: &crate::db::DbPool, project_id: i64, org_id: i64) {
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
    async fn list_all_events_org_scoped_returns_only_that_org() {
        let pool = open_test_db().await;
        let org_a = insert_org(&pool, "ev-org-a").await;
        let org_b = insert_org(&pool, "ev-org-b").await;
        insert_project(&pool, 101, org_a).await;
        insert_project(&pool, 102, org_b).await;
        insert_test_event(
            &pool,
            "ea1",
            101,
            100,
            Some("fpa"),
            Some("error"),
            Some("A"),
        )
        .await;
        insert_test_event(
            &pool,
            "eb1",
            102,
            200,
            Some("fpb"),
            Some("error"),
            Some("B"),
        )
        .await;

        let filter = EventFilter::default();
        let page = Page::new(None, None);

        let scoped = list_all_events(&pool, &filter, &page, Some(org_a))
            .await
            .unwrap();
        assert_eq!(scoped.total, 1);
        assert_eq!(scoped.items[0].event_id, "ea1");

        let all = list_all_events(&pool, &filter, &page, None).await.unwrap();
        assert_eq!(all.total, 2);
    }

    #[tokio::test]
    async fn list_all_events_org_b_scoped_excludes_org_a() {
        let pool = open_test_db().await;
        let org_a = insert_org(&pool, "ev2-org-a").await;
        let org_b = insert_org(&pool, "ev2-org-b").await;
        insert_project(&pool, 201, org_a).await;
        insert_project(&pool, 202, org_b).await;
        insert_test_event(
            &pool,
            "ec1",
            201,
            100,
            Some("fpc"),
            Some("error"),
            Some("C"),
        )
        .await;
        insert_test_event(
            &pool,
            "ec2",
            201,
            150,
            Some("fpc2"),
            Some("error"),
            Some("C2"),
        )
        .await;
        insert_test_event(
            &pool,
            "ed1",
            202,
            200,
            Some("fpd"),
            Some("error"),
            Some("D"),
        )
        .await;

        let filter = EventFilter::default();
        let page = Page::new(None, None);

        let scoped_b = list_all_events(&pool, &filter, &page, Some(org_b))
            .await
            .unwrap();
        assert_eq!(scoped_b.total, 1);
        assert_eq!(scoped_b.items[0].event_id, "ed1");
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    // The defect: anchored to raw `now`, the last daily bucket spanned
    // [Aug 09 23:23, Aug 10 23:23) — it held today's events under yesterday's
    // label. Asserted at fixed instants because a real-clock assertion only
    // catches it if CI happens to run near UTC midnight.
    #[test]
    fn daily_histogram_buckets_floor_to_utc_midnight() {
        for now in ["2026-08-10T23:23:00Z", "2026-08-10T00:01:00Z"] {
            let start = histogram_start(at(now), 86400, 7);
            assert_eq!(
                start,
                at("2026-08-04T00:00:00Z"),
                "7d window from {now} must start at a UTC midnight"
            );
            // Last bucket is today, and carries today's label.
            let last = start + chrono::Duration::seconds(86400 * 6);
            assert_eq!(last, at("2026-08-10T00:00:00Z"));
            assert_eq!(last.format("%b %d").to_string(), "Aug 10");
        }

        // Same shape for the longer daily periods.
        assert_eq!(
            histogram_start(at("2026-08-10T23:23:00Z"), 86400, 30),
            at("2026-07-12T00:00:00Z")
        );
    }

    // 365d buckets weekly, so it floors to the start of the ISO week, not the day.
    #[test]
    fn weekly_histogram_buckets_floor_to_week_start() {
        // 2026-08-10 is a Monday; 2026-08-13 a Thursday. Both sit in the same week
        // and must produce the same window.
        let from_monday = histogram_start(at("2026-08-10T09:00:00Z"), 86400 * 7, 52);
        let from_thursday = histogram_start(at("2026-08-13T09:00:00Z"), 86400 * 7, 52);
        assert_eq!(from_monday, from_thursday);
        assert_eq!(from_monday, at("2025-08-18T00:00:00Z"));

        let last = from_monday + chrono::Duration::seconds(86400 * 7 * 51);
        assert_eq!(last, at("2026-08-10T00:00:00Z"), "last bucket is this week");
    }

    // 1h and 24h are genuinely rolling windows and must keep tracking `now`.
    #[test]
    fn intraday_histogram_buckets_stay_rolling() {
        let now = at("2026-08-10T23:23:00Z");
        assert_eq!(histogram_start(now, 3600, 24), at("2026-08-09T23:23:00Z"));
        assert_eq!(histogram_start(now, 300, 12), at("2026-08-10T22:23:00Z"));
    }

    // Three orgs, because a two-org fixture (or the single-org seed) passes even
    // with the cross-project page scoped to one org. Both directions asserted:
    // the caller's two orgs appear, the third does not.
    #[tokio::test]
    async fn list_all_events_for_orgs_spans_memberships_and_excludes_others() {
        let pool = open_test_db().await;
        let org_a = insert_org(&pool, "evm-org-a").await;
        let org_b = insert_org(&pool, "evm-org-b").await;
        let org_c = insert_org(&pool, "evm-org-c").await;
        insert_project(&pool, 301, org_a).await;
        insert_project(&pool, 302, org_b).await;
        insert_project(&pool, 303, org_c).await;
        for (id, project, ts) in [("ma1", 301, 100), ("mb1", 302, 200), ("mc1", 303, 300)] {
            insert_test_event(&pool, id, project, ts, Some(id), Some("error"), Some(id)).await;
        }

        let filter = EventFilter::default();
        let page = Page::new(None, None);

        let mine = list_all_events_for_orgs(&pool, &filter, &page, vec![org_a, org_b])
            .await
            .unwrap();
        let ids: Vec<&str> = mine.items.iter().map(|e| e.event_id.as_str()).collect();
        assert_eq!(mine.total, 2);
        assert!(ids.contains(&"ma1") && ids.contains(&"mb1"));
        assert!(
            !ids.contains(&"mc1"),
            "another org's events must not appear"
        );

        // An empty entitlement is *nothing*, not the superuser's "everything".
        let none = list_all_events_for_orgs(&pool, &filter, &page, vec![])
            .await
            .unwrap();
        assert_eq!(none.total, 0);
        assert!(none.items.is_empty());
    }

    // The per-item-type list pages (user reports, client reports) filter through
    // `EventFilter`, so the window has to bind in both the count and the page.
    #[tokio::test]
    async fn event_filter_since_ts_windows_count_and_page() {
        let pool = open_test_db().await;
        insert_test_event(&pool, "old", 1, 100, None, Some("error"), Some("A")).await;
        insert_test_event(&pool, "new", 1, 900, None, Some("error"), Some("B")).await;

        let page = Page::new(Some(0), Some(25));

        let all = list_all_events(&pool, &EventFilter::default(), &page, None)
            .await
            .unwrap();
        assert_eq!(all.total, 2);

        let filter = EventFilter {
            since_ts: Some(500),
            ..Default::default()
        };
        let windowed = list_all_events(&pool, &filter, &page, None).await.unwrap();
        assert_eq!(windowed.total, 1);
        assert_eq!(windowed.items[0].event_id, "new");
    }

    const TRACE_A: &str = "aaaaaaaabbbbbbbbccccccccdddddddd";
    const TRACE_B: &str = "aaaaaaaabbbbbbbbcccccccc11111111";

    async fn insert_traced_event(
        pool: &crate::db::DbPool,
        event_id: &str,
        project_id: i64,
        trace_id: &str,
        title: &str,
    ) {
        insert_test_event(
            pool,
            event_id,
            project_id,
            100,
            None,
            Some("error"),
            Some(title),
        )
        .await;
        sqlx::query(sql!("UPDATE events SET trace_id = ?1 WHERE event_id = ?2"))
            .bind(trace_id)
            .bind(event_id)
            .execute(pool)
            .await
            .unwrap();
    }

    // `map_event_summary` reads `trace_id` by name, so a SELECT that forgets it
    // builds clean and panics at runtime. Every listing path gets executed here.
    #[tokio::test]
    async fn every_event_listing_carries_the_trace_id() {
        let pool = open_test_db().await;
        insert_traced_event(&pool, "t1", 1, TRACE_A, "traced").await;
        sqlx::query(sql!(
            "UPDATE events SET fingerprint = 'fp1' WHERE event_id = 't1'"
        ))
        .execute(&pool)
        .await
        .unwrap();
        insert_test_event(
            &pool,
            "t2",
            1,
            100,
            Some("fp1"),
            Some("error"),
            Some("plain"),
        )
        .await;

        let page = Page::new(None, None);
        let trace_of = |items: &[EventSummary], id: &str| {
            items
                .iter()
                .find(|e| e.event_id == id)
                .unwrap()
                .trace_id
                .clone()
        };

        for items in [
            list_all_events(&pool, &EventFilter::default(), &page, None)
                .await
                .unwrap()
                .items,
            list_events(&pool, 1, &page, 0).await.unwrap().items,
            list_events_for_issue(&pool, 1, "fp1", &page)
                .await
                .unwrap()
                .items,
        ] {
            assert_eq!(trace_of(&items, "t1").as_deref(), Some(TRACE_A));
            assert_eq!(
                trace_of(&items, "t2"),
                None,
                "an untraced event stays empty"
            );
        }
    }

    // The event list narrows to one trace on the full id and on a prefix, and
    // the count has to narrow with it or the pager offers pages that cannot fill.
    #[tokio::test]
    async fn trace_filter_matches_full_id_and_prefix() {
        let pool = open_test_db().await;
        insert_traced_event(&pool, "ta1", 1, TRACE_A, "boom").await;
        insert_traced_event(&pool, "ta2", 1, TRACE_A, "bang").await;
        insert_traced_event(&pool, "tb1", 1, TRACE_B, "thud").await;
        insert_test_event(&pool, "tn1", 1, 100, None, Some("error"), Some("no trace")).await;

        let page = Page::new(None, None);

        let exact = EventFilter {
            trace_id: Some(TRACE_A.to_string()),
            ..Default::default()
        };
        let got = list_all_events(&pool, &exact, &page, None).await.unwrap();
        assert_eq!(got.total, 2);
        assert_eq!(got.items.len(), 2);

        // 24 shared characters: both traces, neither of the untraced rows.
        let prefix = EventFilter {
            trace_id: Some(TRACE_A[..24].to_string()),
            ..Default::default()
        };
        let got = list_all_events(&pool, &prefix, &page, None).await.unwrap();
        assert_eq!(got.total, 3);

        let miss = EventFilter {
            trace_id: Some("ffffffff".to_string()),
            ..Default::default()
        };
        assert_eq!(
            list_all_events(&pool, &miss, &page, None)
                .await
                .unwrap()
                .total,
            0
        );
    }

    // Pasting a trace id into the search box must find the trace without
    // costing the title search its own matches.
    #[tokio::test]
    async fn search_matches_trace_ids_as_well_as_titles() {
        let pool = open_test_db().await;
        insert_traced_event(&pool, "sa1", 1, TRACE_A, "boom").await;
        insert_test_event(&pool, "sn1", 1, 100, None, Some("error"), Some("boom")).await;

        let page = Page::new(None, None);

        let by_trace = EventFilter {
            query: Some(TRACE_A.to_uppercase()),
            ..Default::default()
        };
        let got = list_all_events(&pool, &by_trace, &page, None)
            .await
            .unwrap();
        assert_eq!(got.total, 1);
        assert_eq!(got.items[0].event_id, "sa1");

        let by_title = EventFilter {
            query: Some("boom".to_string()),
            ..Default::default()
        };
        let got = list_all_events(&pool, &by_title, &page, None)
            .await
            .unwrap();
        assert_eq!(got.total, 2, "a word search still only reads the title");
    }

    #[tokio::test]
    async fn title_search_is_case_insensitive() {
        let pool = open_test_db().await;
        let now = chrono::Utc::now().timestamp();
        insert_test_event(
            &pool,
            "ci1",
            1,
            now - 60,
            Some("fp-ci"),
            Some("error"),
            Some("Connection Reset"),
        )
        .await;

        let filter = EventFilter {
            query: Some("connection RESET".to_string()),
            ..Default::default()
        };
        let page = Page::new(None, None);
        let got = list_all_events(&pool, &filter, &page, None).await.unwrap();
        assert_eq!(got.total, 1);

        let filter = IssueFilter {
            query: Some("connection RESET".to_string()),
            ..Default::default()
        };
        let buckets = project_event_histogram(&pool, 1, &filter, "24h")
            .await
            .unwrap();
        assert_eq!(buckets.iter().map(|(_, c)| c).sum::<f32>(), 1.0);
    }

    // The lookup only redirects when it is unambiguous: a prefix shared by two
    // traces has no single waterfall to land on.
    #[tokio::test]
    async fn resolve_trace_id_needs_a_single_match() {
        let pool = open_test_db().await;
        let org = insert_org(&pool, "trace-org").await;
        let other = insert_org(&pool, "trace-org-other").await;
        insert_project(&pool, 401, org).await;
        insert_traced_event(&pool, "ra1", 401, TRACE_A, "boom").await;
        insert_traced_event(&pool, "rb1", 401, TRACE_B, "bang").await;

        let hit = resolve_trace_id(&pool, TRACE_A, None, None).await.unwrap();
        assert_eq!(hit, Some((401, TRACE_A.to_string())));

        // Unique prefix resolves to the full id.
        let hit = resolve_trace_id(&pool, &TRACE_A[..25], None, None)
            .await
            .unwrap();
        assert_eq!(hit, Some((401, TRACE_A.to_string())));

        // Shared prefix is ambiguous.
        assert!(resolve_trace_id(&pool, &TRACE_A[..24], None, None)
            .await
            .unwrap()
            .is_none());

        // Another org's trace is not reachable, and an empty entitlement reaches nothing.
        assert!(resolve_trace_id(&pool, TRACE_A, None, Some(&[other]))
            .await
            .unwrap()
            .is_none());
        assert!(resolve_trace_id(&pool, TRACE_A, None, Some(&[]))
            .await
            .unwrap()
            .is_none());
        assert!(resolve_trace_id(&pool, TRACE_A, Some(999), None)
            .await
            .unwrap()
            .is_none());
    }

    /// A distributed trace is in several projects at once. Grouping by
    /// (trace, project) made that read as ambiguous, so pasting the id of the
    /// only kind of trace worth looking up fell through to the event list.
    #[tokio::test]
    async fn resolve_trace_id_lands_on_a_project_when_the_trace_spans_several() {
        let pool = open_test_db().await;
        let org = insert_org(&pool, "cross-org").await;
        insert_project(&pool, 410, org).await;
        insert_project(&pool, 411, org).await;
        insert_traced_event(&pool, "c1", 411, TRACE_A, "boom").await;
        insert_traced_event(&pool, "c2", 410, TRACE_A, "bang").await;

        assert_eq!(
            resolve_trace_id(&pool, TRACE_A, None, None).await.unwrap(),
            Some((410, TRACE_A.to_string())),
            "lowest project id, deterministically; the page banners the rest"
        );

        // Narrowing still wins, and the scope still holds.
        assert_eq!(
            resolve_trace_id(&pool, TRACE_A, Some(411), None)
                .await
                .unwrap(),
            Some((411, TRACE_A.to_string()))
        );
        assert!(resolve_trace_id(&pool, TRACE_A, None, Some(&[]))
            .await
            .unwrap()
            .is_none());
    }

    async fn firehose_plan<'c, E>(executor: E, filter: &EventFilter) -> Vec<String>
    where
        E: sqlx::Executor<'c, Database = crate::db::Db>,
    {
        #[cfg(feature = "sqlite")]
        let (explain, detail_col) = ("EXPLAIN QUERY PLAN ", 3);
        #[cfg(not(feature = "sqlite"))]
        let (explain, detail_col) = ("EXPLAIN ", 0);

        let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(explain);
        push_all_events_page(&mut qb, filter, &Page::new(None, None), None);
        qb.build()
            .fetch_all(executor)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(detail_col))
            .collect()
    }

    /// The cross-project firehose filtered by type walks `idx_events_type_time`
    /// in order; no other index serves `item_type = ? ORDER BY timestamp DESC`.
    #[tokio::test]
    async fn firehose_type_filter_plan_walks_the_type_time_index() {
        let pool = open_test_db().await;
        sqlx::query(sql!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 3000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, trace_id)
             SELECT 'fh-' || x, CASE x % 3 WHEN 0 THEN 'event' WHEN 1 THEN 'transaction' ELSE 'session' END,
                    1 + x % 30, 'testkey', 1000 + x, 1000 + x, CASE x % 3 WHEN 1 THEN 'tr-' || x END
             FROM seq"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let by_type = EventFilter {
            item_type: Some("transaction".to_string()),
            ..EventFilter::default()
        };

        #[cfg(feature = "sqlite")]
        let plan = {
            crate::queries::test_helpers::seed_sqlite_stat1(
                &pool,
                crate::queries::test_helpers::VIRT1_STAT1,
            )
            .await;
            firehose_plan(&pool, &by_type).await
        };
        #[cfg(not(feature = "sqlite"))]
        let plan = {
            sqlx::query("VACUUM ANALYZE events")
                .execute(&pool)
                .await
                .unwrap();
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            firehose_plan(&mut *tx, &by_type).await
        };

        assert!(
            plan.iter().any(|d| d.contains("idx_events_type_time")),
            "{plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|d| d.contains("TEMP B-TREE") || d.contains("Sort")),
            "{plan:#?}"
        );
    }

    /// 3000 events over 30 projects and 300 issues, every tenth a user report on
    /// the event before it, each with a payload row.
    async fn seed_plan_events(pool: &crate::db::DbPool) {
        sqlx::query(sql!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 3000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at,
                                 level, fingerprint, parent_event_id)
             SELECT 'pe-' || x, CASE WHEN x % 10 = 0 THEN 'user_report' ELSE 'event' END,
                    1 + x % 30, 'testkey', 1000 + x, 1000 + x,
                    CASE x % 3 WHEN 0 THEN 'error' WHEN 1 THEN 'warning' ELSE 'info' END,
                    'fp-' || (x % 300), CASE WHEN x % 10 = 0 THEN 'pe-' || (x - 1) END
             FROM seq"
        ))
        .execute(pool)
        .await
        .unwrap();
        insert_missing_test_payloads(pool).await;
    }

    fn reads_by_scan(plan: &[String]) -> bool {
        plan.iter()
            .any(|d| d.starts_with("SCAN ") || d.contains("Seq Scan"))
    }

    fn sorts(plan: &[String]) -> bool {
        plan.iter()
            .any(|d| d.contains("TEMP B-TREE") || d.contains("Sort"))
    }

    #[tokio::test]
    async fn detail_reads_seek_both_primary_keys() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;

        let mut tx = plan_tx(&pool, &["events", "event_payloads"]).await;
        let mut plans = vec![query_plan(&mut *tx, EVENT_DETAIL_SQL, |q| q.bind("pe-1")).await];
        for select in [
            crate::queries::replays::REPLAY_DETAIL_SQL,
            crate::queries::profiles::PROFILE_DETAIL_SQL,
        ] {
            plans.push(query_plan(&mut *tx, select, |q| q.bind("pe-1").bind(2i64)).await);
        }

        for plan in plans {
            assert!(
                plan.iter().any(|d| d.contains(&pk_index("events"))),
                "{plan:#?}"
            );
            assert!(
                plan.iter().any(|d| d.contains(&pk_index("event_payloads"))),
                "{plan:#?}"
            );
            assert!(!reads_by_scan(&plan), "{plan:#?}");
        }
    }

    #[tokio::test]
    async fn latest_issue_event_plan_walks_the_fingerprint_index() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;

        let mut tx = ordered_plan_tx(&pool, &["events", "event_payloads"]).await;
        let plan = query_plan(&mut *tx, LATEST_ISSUE_EVENT_SQL, |q| {
            q.bind(2i64).bind("fp-1")
        })
        .await;

        assert!(
            plan.iter().any(|d| d.contains("idx_events_fingerprint")),
            "{plan:#?}"
        );
        assert!(
            plan.iter().any(|d| d.contains(&pk_index("event_payloads"))),
            "{plan:#?}"
        );
        assert!(!sorts(&plan), "{plan:#?}");
    }

    #[tokio::test]
    async fn project_events_plan_walks_the_project_time_index() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;

        let mut tx = ordered_plan_tx(&pool, &["events"]).await;
        let plan = query_plan(&mut *tx, PROJECT_EVENTS_SQL, |q| {
            q.bind(1i64).bind(50i64).bind(0i64)
        })
        .await;

        assert!(
            plan.iter().any(|d| d.contains("idx_events_project_time")),
            "{plan:#?}"
        );
        assert!(!sorts(&plan), "{plan:#?}");
    }

    #[tokio::test]
    async fn firehose_level_filter_plan_walks_the_level_index() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;
        let filter = EventFilter {
            project_id: Some(1),
            level: Some("error".to_string()),
            ..EventFilter::default()
        };

        let mut tx = ordered_plan_tx(&pool, &["events"]).await;
        let plan = firehose_plan(&mut *tx, &filter).await;

        assert!(
            plan.iter().any(|d| d.contains("idx_events_level")),
            "{plan:#?}"
        );
        assert!(!sorts(&plan), "{plan:#?}");
    }

    #[tokio::test]
    async fn tail_plan_walks_the_received_index() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;

        let mut tx = plan_tx(&pool, &["events"]).await;
        let plan = query_plan(&mut *tx, TAIL_EVENTS_SQL, |q| q.bind(3990i64)).await;

        assert!(
            plan.iter().any(|d| d.contains("idx_events_received")),
            "{plan:#?}"
        );
        assert!(!sorts(&plan), "{plan:#?}");
    }

    #[tokio::test]
    async fn user_reports_plan_seeks_the_parent_index() {
        let pool = open_test_db().await;
        seed_plan_events(&pool).await;

        let mut tx = plan_tx(&pool, &["events", "event_payloads"]).await;
        let plan = query_plan(
            &mut *tx,
            crate::queries::event_supplements::USER_REPORTS_SQL,
            |q| q.bind("pe-9").bind(11i64),
        )
        .await;

        assert!(
            plan.iter().any(|d| d.contains("idx_events_parent")),
            "{plan:#?}"
        );
        assert!(
            plan.iter().any(|d| d.contains(&pk_index("event_payloads"))),
            "{plan:#?}"
        );
    }

    async fn seed_tag_values(pool: &crate::db::DbPool, rows: &[(&str, String, i64)]) {
        let mut tx = pool.begin().await.unwrap();
        for (key, value, count) in rows {
            sqlx::query(sql!(
                "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count)
                 VALUES (1, 'fp-tags', ?1, ?2, ?3)"
            ))
            .bind(key)
            .bind(value)
            .bind(count)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn tag_facets_keep_every_key_next_to_a_high_cardinality_key() {
        let pool = open_test_db().await;
        let mut rows: Vec<(&str, String, i64)> = (1..=1200)
            .map(|i| ("aaa_user", format!("u{i:04}"), i))
            .collect();
        rows.extend([
            ("mid", "a".to_string(), 30),
            ("mid", "b".to_string(), 20),
            ("zzz_last", "x".to_string(), 7),
        ]);
        seed_tag_values(&pool, &rows).await;

        let facets = get_tag_facets(&pool, 1, "fp-tags").await.unwrap();

        let keys: Vec<&str> = facets.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, ["aaa_user", "mid", "zzz_last"]);
        let user = &facets[0];
        let top: Vec<(&str, u64)> = user
            .top_values
            .iter()
            .map(|v| (v.value.as_str(), v.count))
            .collect();
        assert_eq!(
            top,
            [
                ("u1200", 1200),
                ("u1199", 1199),
                ("u1198", 1198),
                ("u1197", 1197),
                ("u1196", 1196)
            ]
        );
        assert_eq!(user.total_count, (1..=1200u64).sum::<u64>());
        assert_eq!(facets[1].total_count, 50);
        assert_eq!(facets[1].top_values.len(), 2);
        assert_eq!(facets[2].total_count, 7);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn tag_facet_plans_read_the_count_index_without_sorting() {
        let pool = open_test_db().await;
        seed_tag_values(&pool, &[("k", "v".to_string(), 1)]).await;

        let mut tx = plan_tx(&pool, &["issue_tag_values"]).await;
        let totals = query_plan(&mut *tx, TAG_TOTALS_SQL, |q| q.bind(1i64).bind("fp-tags")).await;
        let top = query_plan(&mut *tx, TAG_TOP_VALUES_SQL, |q| {
            q.bind(1i64).bind("fp-tags").bind("k")
        })
        .await;

        for plan in [totals, top] {
            assert!(
                plan.iter()
                    .any(|d| d.contains("idx_issue_tag_values_project_fp_key_count")),
                "{plan:#?}"
            );
            assert!(!sorts(&plan), "{plan:#?}");
        }
    }

    #[tokio::test]
    async fn trace_prefix_seeks_the_trace_index() {
        let pool = open_test_db().await;
        sqlx::query(sql!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 3000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, trace_id)
             SELECT 'tp-' || x, 'event', 1 + x % 30, 'testkey', 1000 + x, 1000 + x,
                    (10000000 + x) || 'aaaaaaaaaaaaaaaaaaaaaaaa'
             FROM seq"
        ))
        .execute(&pool)
        .await
        .unwrap();

        for project_id in [None, Some(5)] {
            let mut tx = plan_tx(&pool, &["events"]).await;
            let plan = builder_plan(&mut *tx, |qb| {
                push_trace_lookup(qb, "10000123", project_id, None);
            })
            .await;

            #[cfg(feature = "sqlite")]
            assert!(
                plan.iter()
                    .any(|d| d.starts_with("SEARCH") && d.contains("trace_id>")),
                "{project_id:?}: {plan:#?}"
            );
            #[cfg(not(feature = "sqlite"))]
            {
                assert!(
                    plan.iter()
                        .any(|d| d.contains("Index Cond") && d.contains("trace_id >=")),
                    "{project_id:?}: {plan:#?}"
                );
                assert!(
                    plan.iter()
                        .any(|d| d.contains("idx_events_trace")
                            && !d.contains("idx_events_trace_list")),
                    "{project_id:?}: {plan:#?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn issue_histogram_labels_today() {
        let pool = open_test_db().await;
        let now = chrono::Utc::now();
        insert_test_event(&pool, "h1", 1, now.timestamp(), Some("fp-h"), None, None).await;

        let buckets = event_histogram(&pool, 1, "fp-h", 30).await.unwrap();
        assert_eq!(buckets.len(), 30);
        let today = now.format("%b %d").to_string();
        assert!(
            buckets.contains(&(today.clone(), 1.0)),
            "{today}: {buckets:?}"
        );
    }
}
