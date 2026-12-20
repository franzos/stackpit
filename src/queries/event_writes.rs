//! Shared event write operations (writer batches for throughput; sync one-at-a-time).
//!
//! - **Writer**: `insert_event_rows_bulk` → accumulators → batched issue/tag/HLL upserts
//! - **Sync CLI**: `insert_event_row` → per-event issue/tag/HLL upserts

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use simple_hll::HyperLogLog;
use sqlx::QueryBuilder;

use crate::db::{dyn_sql, sql, MAX_FN, MIN_FN};
use crate::ingest::models::{
    ItemType, StorableAttachment, StorableEvent, StorageBucket, HLL_REGISTER_COUNT,
};

use crate::ingest::parse_log::{
    compress_log_bytes, compress_log_entry, extract_log_fields, extract_log_timestamp,
    parse_log_entries,
};
use crate::ingest::parse_metric::parse_metric_payload;
use crate::ingest::parse_span::{
    extract_span_fields, extract_span_fields_from_value, SpanFields, MAX_EMBEDDED_SPANS,
};

/// Max events per multi-row INSERT chunk. 25 bind params per event;
/// SQLite's SQLITE_MAX_VARIABLE_NUMBER is 32766, so 32766 / 25 = 1310.
/// We use 1300 for a comfortable margin. The chunk's `event_payloads` insert
/// binds 2 per row, well inside the limit.
const BULK_CHUNK_SIZE: usize = 1300;

/// Max spans per multi-row INSERT chunk. 13 bind params per span;
/// 32766 / 13 = 2520, use 2500 for margin.
const SPAN_BULK_CHUNK_SIZE: usize = 2500;

/// Max metrics per multi-row INSERT chunk. 8 bind params per metric;
/// 32766 / 8 = 4095, use 4000 for margin.
const METRIC_BULK_CHUNK_SIZE: usize = 4000;

/// Max logs per multi-row INSERT chunk. 11 bind params per log;
/// 32766 / 11 = 2978, use 2900 for margin.
const LOG_BULK_CHUNK_SIZE: usize = 2900;

/// Max tags per multi-row INSERT chunk. 5 bind params per tag;
/// SQLite's SQLITE_MAX_VARIABLE_NUMBER is 32766, so 32766 / 5 = 6553.
/// We use 6000 for a comfortable margin.
const TAG_CHUNK_SIZE: usize = 6000;

/// Single source of truth for the `events` insert column list. The bind order in
/// `push_event_row` must match this exactly.
const EVENT_COLUMNS: &str = "event_id, item_type, project_id, public_key, timestamp, level, platform, release, environment, server_name, transaction_name, title, sdk_name, sdk_version, fingerprint, monitor_slug, session_status, parent_event_id, trace_id, duration_ms, span_id, parent_span_id, start_ms, trace_op, trace_status";

/// Push one event row's bind values in `EVENT_COLUMNS` order. Shared by the
/// single-row and bulk insert paths so the column/bind order lives in one place.
fn push_event_row(
    mut b: sqlx::query_builder::Separated<'_, crate::db::Db, &'static str>,
    event: &StorableEvent,
) {
    b.push_bind(&event.event_id);
    b.push_bind(event.item_type.as_str());
    b.push_bind(event.project_id as i64);
    b.push_bind(&event.public_key);
    b.push_bind(event.timestamp);
    b.push_bind(event.level.as_ref().map(|l| l.as_str()));
    b.push_bind(&event.platform);
    b.push_bind(&event.release);
    b.push_bind(&event.environment);
    b.push_bind(&event.server_name);
    b.push_bind(&event.transaction_name);
    b.push_bind(&event.title);
    b.push_bind(&event.sdk_name);
    b.push_bind(&event.sdk_version);
    b.push_bind(&event.fingerprint);
    b.push_bind(&event.monitor_slug);
    b.push_bind(&event.session_status);
    b.push_bind(&event.parent_event_id);
    b.push_bind(&event.trace_id);
    b.push_bind(event.duration_ms);
    b.push_bind(&event.span_id);
    b.push_bind(&event.parent_span_id);
    b.push_bind(event.start_ms);
    let (trace_op, trace_status) = stored_trace_op_and_status(event);
    b.push_bind(trace_op);
    b.push_bind(trace_status);
}

/// `trace_op` / `trace_status` column values. A transaction without one stores `''`,
/// which the `stackpit migrate` backfill reads as done; NULL means not yet backfilled.
fn stored_trace_op_and_status(event: &StorableEvent) -> (Option<&str>, Option<&str>) {
    if event.item_type != ItemType::Transaction {
        return (None, None);
    }
    (
        Some(event.trace_op.as_deref().unwrap_or_default()),
        Some(event.trace_status.as_deref().unwrap_or_default()),
    )
}

/// Insert an event row and its payload, ignoring a duplicate `event_id`. Returns `true` if it was actually new.
pub async fn insert_event_row(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    event: &StorableEvent,
) -> Result<bool> {
    let inserted = bulk_insert_events_table(tx, &[&event]).await?;
    Ok(!inserted.is_empty())
}

/// `INSERT ... (cols) VALUES` prefix and trailing conflict clause.
///
/// `conflict_col` names the unique column that makes the insert idempotent via
/// `ON CONFLICT (col) DO NOTHING`; `None` means no conflict handling at all
/// (e.g. metrics/logs).
struct InsertIgnore {
    prefix: String,
    suffix: String,
}

fn insert_ignore(table: &str, cols: &str, conflict_col: Option<&str>) -> InsertIgnore {
    InsertIgnore {
        prefix: format!("INSERT INTO {table} ({cols}) "),
        suffix: conflict_col.map_or_else(String::new, |col| {
            format!(" ON CONFLICT ({col}) DO NOTHING")
        }),
    }
}

/// Bulk-insert multiple event rows, routing each to the correct table.
///
/// Spans go to the spans table, metrics to the metrics table, logs to
/// the logs table, and everything else to the events table.
///
/// Returns the set of events-table `event_id`s that were genuinely inserted (duplicates dropped by `ON CONFLICT DO NOTHING` are excluded so callers don't over-count retried events); spans, metrics, and logs never contribute to this set.
pub async fn insert_event_rows_bulk(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    events: &[&StorableEvent],
) -> Result<HashSet<String>> {
    if events.is_empty() {
        return Ok(HashSet::new());
    }

    let mut regular: Vec<&&StorableEvent> = Vec::new();
    let mut spans: Vec<&&StorableEvent> = Vec::new();
    let mut metrics: Vec<&&StorableEvent> = Vec::new();
    let mut logs: Vec<&&StorableEvent> = Vec::new();

    for event in events {
        match event.item_type.storage_bucket() {
            StorageBucket::Spans => spans.push(event),
            StorageBucket::Metrics => metrics.push(event),
            StorageBucket::Logs => logs.push(event),
            StorageBucket::Events => regular.push(event),
        }
    }

    let mut inserted_ids = HashSet::new();
    if !regular.is_empty() {
        inserted_ids = bulk_insert_events_table(tx, &regular).await?;
        // Replay display metadata goes in its own table rather than as columns on
        // `events`: six more binds per event would push a full BULK_CHUNK_SIZE
        // chunk past SQLite's 32766 variable limit, and only under load. Filtered
        // to replays so no other item type pays for it, and to rows that were
        // genuinely inserted so a retried flush does not duplicate.
        let replays: Vec<&&StorableEvent> = regular
            .iter()
            .filter(|e| e.item_type == ItemType::ReplayEvent)
            .filter(|e| inserted_ids.contains(&e.event_id))
            .copied()
            .collect();
        if !replays.is_empty() {
            bulk_insert_replay_metadata(tx, &replays).await?;
        }
    }
    if !spans.is_empty() {
        bulk_insert_spans_table(tx, &spans).await?;
    }
    // Transactions carry child spans inline; pull them into the spans table so
    // the trace waterfall has rows to render.
    let embedded = extract_embedded_spans(&regular);
    if !embedded.is_empty() {
        bulk_insert_span_rows(tx, &embedded).await?;
    }
    if !metrics.is_empty() {
        bulk_insert_metrics_table(tx, &metrics).await?;
    }
    if !logs.is_empty() {
        bulk_insert_logs_table(tx, &logs).await?;
    }

    Ok(inserted_ids)
}

/// Bulk-insert into the events table, then `event_payloads` for the rows that
/// were new, returning only the `event_id`s actually inserted via `RETURNING event_id`; both SQLite (>= 3.35) and Postgres return only genuinely-inserted rows through the conflict clause.
async fn bulk_insert_events_table(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    events: &[&&StorableEvent],
) -> Result<HashSet<String>> {
    let dialect = insert_ignore("events", EVENT_COLUMNS, Some("event_id"));
    let payloads = insert_ignore("event_payloads", "event_id, payload", Some("event_id"));

    let mut inserted = HashSet::with_capacity(events.len());
    for chunk in events.chunks(BULK_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(&dialect.prefix);

        builder.push_values(chunk.iter(), |b, event| push_event_row(b, event));

        builder.push(&dialect.suffix);
        builder.push(" RETURNING event_id");

        let ids: HashSet<String> = builder
            .build_query_scalar()
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect();

        // A duplicate within one chunk is returned once, so it gets one payload row.
        let mut new_rows: Vec<&StorableEvent> = Vec::with_capacity(ids.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
        for event in chunk {
            if ids.contains(&event.event_id) && seen.insert(event.event_id.as_str()) {
                new_rows.push(event);
            }
        }
        if !new_rows.is_empty() {
            let mut builder = QueryBuilder::<crate::db::Db>::new(&payloads.prefix);
            builder.push_values(new_rows, |mut b, event| {
                b.push_bind(&event.event_id);
                b.push_bind(&event.payload);
            });
            builder.push(&payloads.suffix);
            builder.build().execute(&mut **tx).await?;
        }

        inserted.extend(ids);
    }

    Ok(inserted)
}

struct SpanRow {
    span_id: String,
    project_id: i64,
    public_key: String,
    timestamp: i64,
    release: Option<String>,
    environment: Option<String>,
    trace_id: Option<String>,
    parent_span_id: Option<String>,
    op: Option<String>,
    description: Option<String>,
    status: Option<String>,
    duration_ms: Option<i64>,
    start_ms: Option<i64>,
}

/// Build a SpanRow from already-extracted fields and its source event.
/// `trace_id_fallback` differs for standalone vs embedded spans.
fn span_row_from_fields(
    fields: SpanFields,
    event: &StorableEvent,
    timestamp: i64,
    trace_id_fallback: Option<&str>,
    default_span_id: String,
) -> SpanRow {
    SpanRow {
        span_id: fields.span_id.unwrap_or(default_span_id),
        project_id: event.project_id as i64,
        public_key: event.public_key.clone(),
        timestamp,
        release: event.release.clone(),
        environment: event.environment.clone(),
        trace_id: fields
            .trace_id
            .or_else(|| trace_id_fallback.map(str::to_string)),
        parent_span_id: fields.parent_span_id,
        op: fields.op,
        description: fields.description,
        status: fields.status,
        duration_ms: fields.duration_ms,
        start_ms: fields.start_ms,
    }
}

/// Max replay-metadata rows per chunk. 8 bind params per row;
/// 32766 / 8 = 4095, use 4000 for margin.
const REPLAY_META_CHUNK_SIZE: usize = 4000;

const REPLAY_META_COLUMNS: &str =
    "event_id, project_id, duration_ms, url, user_label, browser, os, error_count";

/// A replay event's payload as JSON, whether or not it has been compressed yet.
fn replay_payload_json(event: &StorableEvent) -> Option<serde_json::Value> {
    if event.compressed {
        super::events::decompress_payload(&event.payload).ok()
    } else {
        serde_json::from_slice(&event.payload).ok()
    }
}

/// Populate `replay_metadata` for replays inserted in this transaction.
///
/// `error_count` comes from the pure `extract_error_ids`, **not** from
/// `get_replay_errors`: that takes a `&DbPool` and would query a separate pooled
/// connection, which cannot see this transaction's uncommitted inserts. A replay
/// flushed alongside its own error events — the normal SDK pattern — would
/// silently undercount.
async fn bulk_insert_replay_metadata(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    replays: &[&&StorableEvent],
) -> Result<()> {
    let rows: Vec<(&str, i64, crate::ingest::replay_meta::ReplayMeta)> = replays
        .iter()
        .map(|event| {
            let meta = match replay_payload_json(event) {
                Some(json) => {
                    let errors = super::replays::extract_error_ids(&json).len() as i64;
                    crate::ingest::replay_meta::extract(&json, errors)
                }
                // An unparseable payload still gets a row, so the join is uniform.
                None => crate::ingest::replay_meta::ReplayMeta::default(),
            };
            (event.event_id.as_str(), event.project_id as i64, meta)
        })
        .collect();

    // A retried flush must not double-insert; the event_id primary key carries it.
    let dialect = insert_ignore("replay_metadata", REPLAY_META_COLUMNS, Some("event_id"));

    for chunk in rows.chunks(REPLAY_META_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(&dialect.prefix);
        builder.push_values(chunk.iter(), |mut b, (event_id, project_id, meta)| {
            b.push_bind(*event_id);
            b.push_bind(*project_id);
            b.push_bind(meta.duration_ms);
            b.push_bind(meta.url.as_deref());
            b.push_bind(meta.user_label.as_deref());
            b.push_bind(meta.browser.as_deref());
            b.push_bind(meta.os.as_deref());
            b.push_bind(meta.error_count);
        });
        builder.push(&dialect.suffix);
        builder.build().execute(&mut **tx).await?;
    }

    Ok(())
}

async fn bulk_insert_spans_table(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    spans: &[&&StorableEvent],
) -> Result<()> {
    let rows: Vec<SpanRow> = spans
        .iter()
        .map(|event| {
            // Prefer fields pre-extracted at parse time; fall back to the
            // payload for events that didn't come through envelope parsing.
            let fields = match &event.span_fields {
                Some(f) => f.clone(),
                None => extract_span_fields(&event.payload),
            };
            let default_id = event.event_id.clone();
            span_row_from_fields(fields, event, event.timestamp, None, default_id)
        })
        .collect();

    bulk_insert_span_rows(tx, &rows).await
}

/// Pull child spans out of each transaction payload (capped per transaction).
/// Trace id falls back to the parent transaction's `contexts.trace.trace_id`.
fn extract_embedded_spans(events: &[&&StorableEvent]) -> Vec<SpanRow> {
    let mut rows = Vec::new();
    for event in events {
        if event.item_type != ItemType::Transaction {
            continue;
        }

        // Prefer spans pre-extracted at parse time. event.trace_id was set from
        // the same contexts.trace.trace_id the old payload re-parse read.
        if let Some(embedded) = &event.embedded_spans {
            for es in embedded {
                let Some(span_id) = es.fields.span_id.clone() else {
                    continue;
                };
                rows.push(span_row_from_fields(
                    es.fields.clone(),
                    event,
                    es.timestamp.unwrap_or(event.timestamp),
                    event.trace_id.as_deref(),
                    span_id,
                ));
            }
            continue;
        }

        // Fallback: decompress and re-parse the payload.
        let json: Option<serde_json::Value> = zstd::decode_all(event.payload.as_slice())
            .ok()
            .or_else(|| Some(event.payload.clone()))
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());

        let Some(json) = json else { continue };
        let Some(spans) = json.get("spans").and_then(|s| s.as_array()) else {
            continue;
        };

        let parent_trace = json
            .get("contexts")
            .and_then(|c| c.get("trace"))
            .and_then(|t| t.get("trace_id"))
            .and_then(|v| v.as_str())
            .and_then(crate::ingest::ids::sanitize_id)
            .or_else(|| event.trace_id.clone());

        if spans.len() > MAX_EMBEDDED_SPANS {
            tracing::warn!(
                event_id = %event.event_id,
                span_count = spans.len(),
                "transaction has more than {MAX_EMBEDDED_SPANS} child spans; capping"
            );
        }

        for child in spans.iter().take(MAX_EMBEDDED_SPANS) {
            let fields = extract_span_fields_from_value(child);
            // No span_id means we can't dedupe it -- skip rather than collide
            // on the parent event_id.
            let Some(span_id) = fields.span_id.clone() else {
                continue;
            };
            let ts = child
                .get("timestamp")
                .and_then(serde_json::Value::as_f64)
                .map(|f| f.round() as i64)
                .unwrap_or(event.timestamp);
            rows.push(span_row_from_fields(
                fields,
                event,
                ts,
                parent_trace.as_deref(),
                span_id,
            ));
        }
    }
    rows
}

/// Shared chunked INSERT for span rows (standalone and embedded share this).
async fn bulk_insert_span_rows(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    rows: &[SpanRow],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }

    let dialect = insert_ignore(
        "spans",
        "span_id, project_id, public_key, timestamp, release, environment, trace_id, parent_span_id, op, description, status, duration_ms, start_ms",
        Some("span_id"),
    );

    for chunk in rows.chunks(SPAN_BULK_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(&dialect.prefix);

        builder.push_values(chunk.iter(), |mut b, row| {
            b.push_bind(&row.span_id);
            b.push_bind(row.project_id);
            b.push_bind(&row.public_key);
            b.push_bind(row.timestamp);
            b.push_bind(&row.release);
            b.push_bind(&row.environment);
            b.push_bind(&row.trace_id);
            b.push_bind(&row.parent_span_id);
            b.push_bind(&row.op);
            b.push_bind(&row.description);
            b.push_bind(&row.status);
            b.push_bind(row.duration_ms);
            b.push_bind(row.start_ms);
        });

        builder.push(&dialect.suffix);

        builder.build().execute(&mut **tx).await?;
    }

    Ok(())
}

async fn bulk_insert_metrics_table(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    metrics: &[&&StorableEvent],
) -> Result<()> {
    struct MetricRow {
        project_id: i64,
        public_key: String,
        timestamp: i64,
        mri: String,
        metric_type: String,
        value: f64,
        tags: Option<String>,
        values_json: Option<String>,
    }

    let rows: Vec<MetricRow> = metrics
        .iter()
        .flat_map(|event| {
            parse_metric_payload(&event.payload)
                .into_iter()
                .map(
                    |(mri, metric_type, value, tags, values_json, bucket_ts)| MetricRow {
                        project_id: event.project_id as i64,
                        public_key: event.public_key.clone(),
                        timestamp: bucket_ts.unwrap_or(event.timestamp),
                        mri,
                        metric_type,
                        value,
                        tags,
                        values_json,
                    },
                )
                .collect::<Vec<_>>()
        })
        .collect();

    let dialect = insert_ignore(
        "metrics",
        "project_id, public_key, timestamp, mri, metric_type, value, tags, \"values\"",
        None,
    );

    for chunk in rows.chunks(METRIC_BULK_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(&dialect.prefix);

        builder.push_values(chunk.iter(), |mut b, row| {
            b.push_bind(row.project_id);
            b.push_bind(&row.public_key);
            b.push_bind(row.timestamp);
            b.push_bind(&row.mri);
            b.push_bind(&row.metric_type);
            b.push_bind(row.value);
            b.push_bind(&row.tags);
            b.push_bind(&row.values_json);
        });

        builder.push(&dialect.suffix);

        builder.build().execute(&mut **tx).await?;
    }

    Ok(())
}

async fn bulk_insert_logs_table(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    logs: &[&&StorableEvent],
) -> Result<()> {
    struct LogRow {
        payload: Vec<u8>,
        project_id: i64,
        public_key: String,
        timestamp: i64,
        release: Option<String>,
        environment: Option<String>,
        trace_id: Option<String>,
        span_id: Option<String>,
        level: Option<String>,
        body: Option<String>,
        attributes: Option<String>,
    }

    let rows: Vec<LogRow> = logs
        .iter()
        .flat_map(|event| {
            // Prefer entries pre-extracted at parse time; fall back to
            // decompressing and re-parsing the payload otherwise.
            if let Some(entries) = &event.log_entries {
                return entries
                    .iter()
                    .map(|entry| LogRow {
                        payload: if entry.compressed {
                            entry.payload.clone()
                        } else {
                            compress_log_bytes(&entry.payload)
                        },
                        project_id: event.project_id as i64,
                        public_key: event.public_key.clone(),
                        timestamp: entry.timestamp.unwrap_or(event.timestamp),
                        release: event.release.clone(),
                        environment: event.environment.clone(),
                        trace_id: entry.fields.trace_id.clone(),
                        span_id: entry.fields.span_id.clone(),
                        level: entry.fields.level.clone(),
                        body: entry.fields.body.clone(),
                        attributes: entry.fields.attributes.clone(),
                    })
                    .collect::<Vec<_>>();
            }
            let entries = parse_log_entries(&event.payload);
            entries
                .into_iter()
                .map(|entry| {
                    let fields = extract_log_fields(&entry);
                    let entry_ts = extract_log_timestamp(&entry).unwrap_or(event.timestamp);
                    let entry_payload = compress_log_entry(&entry);
                    LogRow {
                        payload: entry_payload,
                        project_id: event.project_id as i64,
                        public_key: event.public_key.clone(),
                        timestamp: entry_ts,
                        release: event.release.clone(),
                        environment: event.environment.clone(),
                        trace_id: fields.trace_id,
                        span_id: fields.span_id,
                        level: fields.level,
                        body: fields.body,
                        attributes: fields.attributes,
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let dialect = insert_ignore(
        "logs",
        "payload, project_id, public_key, timestamp, release, environment, trace_id, span_id, level, body, attributes",
        None,
    );

    for chunk in rows.chunks(LOG_BULK_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(&dialect.prefix);

        builder.push_values(chunk.iter(), |mut b, row| {
            b.push_bind(&row.payload);
            b.push_bind(row.project_id);
            b.push_bind(&row.public_key);
            b.push_bind(row.timestamp);
            b.push_bind(&row.release);
            b.push_bind(&row.environment);
            b.push_bind(&row.trace_id);
            b.push_bind(&row.span_id);
            b.push_bind(&row.level);
            b.push_bind(&row.body);
            b.push_bind(&row.attributes);
        });

        builder.push(&dialect.suffix);

        builder.build().execute(&mut **tx).await?;
    }

    Ok(())
}

/// Upsert the issue row, tag counts, and HLL user counter for a new event.
/// Only call this when `insert_event_row` returned `true` and there's a fingerprint.
/// Runs in the caller's transaction, which also holds the event row.
pub async fn upsert_issue_from_event(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    event: &StorableEvent,
) -> Result<()> {
    let fp = match event.fingerprint.as_deref() {
        Some(fp) => fp,
        None => return Ok(()),
    };

    let upsert_sql = format!(
        "INSERT INTO issues (fingerprint, project_id, title, level, first_seen, last_seen, event_count, status, item_type)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'unresolved', ?8)
         ON CONFLICT(project_id, fingerprint) DO UPDATE SET
             first_seen = {MIN_FN}(issues.first_seen, excluded.first_seen),
             last_seen = {MAX_FN}(issues.last_seen, excluded.last_seen),
             event_count = issues.event_count + excluded.event_count,
             title = COALESCE(excluded.title, issues.title),
             level = COALESCE(excluded.level, issues.level),
             status = CASE WHEN issues.status = 'resolved' THEN 'unresolved' ELSE issues.status END"
    );
    sqlx::query(dyn_sql(&upsert_sql))
        .bind(fp)
        .bind(event.project_id as i64)
        .bind(&event.title)
        .bind(event.level.as_ref().map(|l| l.as_str()))
        .bind(event.timestamp)
        .bind(event.timestamp)
        .bind(1i64)
        .bind(event.item_type.as_str())
        .execute(&mut **tx)
        .await?;

    for (key, value) in event.issue_tags() {
        sqlx::query(sql!(
            "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT(project_id, fingerprint, tag_key, tag_value) DO UPDATE SET
                 count = issue_tag_values.count + 1"
        ))
        .bind(event.project_id as i64)
        .bind(fp)
        .bind(key)
        .bind(value)
        .execute(&mut **tx)
        .await?;
    }

    // HLL read-modify-write inside the transaction to avoid lost-update races.
    if let Some(ref user_id) = event.user_identifier {
        // NULL until the first user is recorded; Postgres rejects decoding it as bytes.
        let existing: Option<(Option<Vec<u8>>,)> = sqlx::query_as(sql!(
            "SELECT user_hll FROM issues WHERE project_id = ?1 AND fingerprint = ?2"
        ))
        .bind(event.project_id as i64)
        .bind(fp)
        .fetch_optional(&mut **tx)
        .await?;

        let mut hll: HyperLogLog<12> = match existing {
            Some((Some(buf),)) if buf.len() == HLL_REGISTER_COUNT => {
                HyperLogLog::with_registers(buf)
            }
            _ => HyperLogLog::new(),
        };
        hll.add_object(user_id);

        sqlx::query(sql!(
            "UPDATE issues SET user_hll = ?1 WHERE project_id = ?2 AND fingerprint = ?3"
        ))
        .bind(hll.get_registers())
        .bind(event.project_id as i64)
        .bind(fp)
        .execute(&mut **tx)
        .await?;
    }

    Ok(())
}

/// Bulk-upsert accumulated tag counts using multi-row INSERT ... ON CONFLICT.
///
/// Keys are `(project_id, fingerprint, tag_key, tag_value)`. Tags are chunked
/// to stay within the database's bind-parameter limit (5 params per tag).
pub async fn bulk_upsert_tag_counts(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    tags: &HashMap<(u64, String, String, String), u64>,
) -> Result<()> {
    if tags.is_empty() {
        return Ok(());
    }

    let mut entries: Vec<_> = tags.iter().collect();
    // Deterministic key order so concurrent writers acquire row locks in the same order.
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));

    for chunk in entries.chunks(TAG_CHUNK_SIZE) {
        let mut builder = QueryBuilder::<crate::db::Db>::new(
            "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count) ",
        );

        builder.push_values(
            chunk.iter(),
            |mut b, ((project_id, fingerprint, key, value), count)| {
                b.push_bind(*project_id as i64);
                b.push_bind(fingerprint.as_str());
                b.push_bind(key.as_str());
                b.push_bind(value.as_str());
                b.push_bind(**count as i64);
            },
        );

        builder.push(
            " ON CONFLICT(project_id, fingerprint, tag_key, tag_value) DO UPDATE SET \
             count = issue_tag_values.count + excluded.count",
        );

        builder.build().execute(&mut **tx).await?;
    }

    Ok(())
}

/// Store an attachment for an event (replaces if one with the same filename exists).
/// Returns false, storing nothing, unless the event exists in `project_id`.
///
/// Accepts any sqlx executor -- `&DbPool`, `&mut PgConnection`, `&mut SqliteConnection`,
/// or a dereferenced transaction (`&mut *tx`).
pub async fn insert_attachment<'e, E>(
    executor: E,
    project_id: u64,
    att: &StorableAttachment,
) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = crate::db::Db>,
{
    #[cfg(feature = "sqlite")]
    let query = sql!(
        "INSERT OR REPLACE INTO attachments (event_id, filename, content_type, data)
         SELECT ?1, ?2, ?3, ?4
         WHERE EXISTS (SELECT 1 FROM events WHERE event_id = ?1 AND project_id = ?5)"
    );
    #[cfg(not(feature = "sqlite"))]
    let query = sql!("INSERT INTO attachments (event_id, filename, content_type, data)
         SELECT ?1, ?2, ?3, ?4
         WHERE EXISTS (SELECT 1 FROM events WHERE event_id = ?1 AND project_id = ?5)
         ON CONFLICT (event_id, filename) DO UPDATE SET content_type = EXCLUDED.content_type, data = EXCLUDED.data");

    let res = sqlx::query(query)
        .bind(&att.event_id)
        .bind(&att.filename)
        .bind(&att.content_type)
        .bind(&att.data)
        .bind(project_id as i64)
        .execute(executor)
        .await?;

    Ok(res.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::models::ItemType;

    fn txn_with_spans(n: usize) -> StorableEvent {
        let spans: Vec<serde_json::Value> = (0..n)
            .map(|i| {
                serde_json::json!({
                    "span_id": format!("s{i}"),
                    "trace_id": "tr",
                    "parent_span_id": "root",
                    "op": "db.query",
                    "start_timestamp": 1700000000.0 + i as f64 / 1000.0,
                    "timestamp": 1700000000.5 + i as f64 / 1000.0,
                    "status": "ok"
                })
            })
            .collect();
        let payload = serde_json::json!({
            "type": "transaction",
            "transaction": "/api/x",
            "contexts": {"trace": {"trace_id": "tr"}},
            "spans": spans,
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        StorableEvent::new(
            "txn".to_string(),
            ItemType::Transaction,
            raw,
            1,
            "k".to_string(),
        )
    }

    #[test]
    fn embedded_spans_extracted_with_start_ms() {
        let e = txn_with_spans(3);
        let r = &e;
        let refs: Vec<&&StorableEvent> = vec![&r];
        let rows = extract_embedded_spans(&refs);
        assert_eq!(rows.len(), 3);
        for row in &rows {
            assert_eq!(row.trace_id.as_deref(), Some("tr"));
            assert!(row.start_ms.is_some());
        }
    }

    #[test]
    fn embedded_spans_capped_at_1000() {
        let e = txn_with_spans(1500);
        let r = &e;
        let refs: Vec<&&StorableEvent> = vec![&r];
        let rows = extract_embedded_spans(&refs);
        assert_eq!(rows.len(), MAX_EMBEDDED_SPANS);
    }

    #[test]
    fn embedded_span_text_and_trace_ids_are_sanitized_on_both_paths() {
        let long = "d".repeat(5000);
        let raw = format!(
            r#"{{"type":"transaction","contexts":{{"trace":{{"trace_id":"0af7651916cd43dd\u0000"}}}},
            "spans":[{{"span_id":"s1","trace_id":"{}","op":"db\u0000","description":"{long}\u0000","status":"o\u0000k"}}]}}"#,
            "a".repeat(65)
        );
        let fallback = StorableEvent::new(
            "txn".to_string(),
            ItemType::Transaction,
            raw.clone().into_bytes(),
            1,
            "k".to_string(),
        );
        let mut pre = fallback.clone();
        crate::ingest::envelope::extract_fields_for_test(
            raw.as_bytes(),
            &ItemType::Transaction,
            &mut pre,
        );
        assert!(pre.embedded_spans.is_some());

        for (path, event) in [("fallback", &fallback), ("pre-extracted", &pre)] {
            let refs: Vec<&&StorableEvent> = vec![&event];
            let rows = extract_embedded_spans(&refs);
            assert_eq!(rows.len(), 1, "{path}");
            assert_eq!(rows[0].trace_id, None, "{path}");
            assert_eq!(rows[0].op.as_deref(), Some("db"), "{path}");
            assert_eq!(
                rows[0].description.as_deref(),
                Some(long.as_str()),
                "{path}"
            );
            assert_eq!(rows[0].status.as_deref(), Some("ok"), "{path}");
        }
    }

    /// The parse-time pre-extracted path must produce the same span rows as
    /// the payload re-parse fallback.
    #[test]
    fn precomputed_embedded_spans_match_payload_fallback() {
        let e_fb = txn_with_spans(3);
        let mut e_pre = txn_with_spans(3);
        let raw = e_pre.payload.clone();
        crate::ingest::envelope::extract_fields_for_test(&raw, &ItemType::Transaction, &mut e_pre);
        assert!(e_pre.embedded_spans.is_some());

        let r_fb = &e_fb;
        let refs_fb: Vec<&&StorableEvent> = vec![&r_fb];
        let r_pre = &e_pre;
        let refs_pre: Vec<&&StorableEvent> = vec![&r_pre];
        let rows_fb = extract_embedded_spans(&refs_fb);
        let rows_pre = extract_embedded_spans(&refs_pre);

        assert_eq!(rows_pre.len(), rows_fb.len());
        for (a, b) in rows_pre.iter().zip(rows_fb.iter()) {
            assert_eq!(a.span_id, b.span_id);
            assert_eq!(a.trace_id, b.trace_id);
            assert_eq!(a.parent_span_id, b.parent_span_id);
            assert_eq!(a.op, b.op);
            assert_eq!(a.status, b.status);
            assert_eq!(a.duration_ms, b.duration_ms);
            assert_eq!(a.start_ms, b.start_ms);
            assert_eq!(a.timestamp, b.timestamp);
        }
    }

    fn replay(event_id: &str, project_id: u64, errors: usize) -> StorableEvent {
        let error_ids: Vec<String> = (0..errors).map(|i| format!("err{i}")).collect();
        let payload = serde_json::json!({
            "type": "replay_event",
            "event_id": event_id,
            "replay_start_timestamp": 1786290528.918_f64,
            "timestamp": 1786290615.471_f64,
            "urls": ["https://example.com/#/account"],
            "user": {"username": "alice"},
            "request": {"headers": {"User-Agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36"}},
            "error_ids": error_ids,
        });
        StorableEvent::new(
            event_id.to_string(),
            ItemType::ReplayEvent,
            serde_json::to_vec(&payload).unwrap(),
            project_id,
            "k".to_string(),
        )
    }

    fn plain_event(event_id: &str, project_id: u64) -> StorableEvent {
        StorableEvent::new(
            event_id.to_string(),
            ItemType::Event,
            serde_json::to_vec(&serde_json::json!({"message": "hi"})).unwrap(),
            project_id,
            "k".to_string(),
        )
    }

    async fn meta_rows(pool: &crate::db::DbPool) -> Vec<(String, Option<i64>, i64)> {
        use sqlx::Row;
        sqlx::query(sql!(
            "SELECT event_id, duration_ms, error_count FROM replay_metadata ORDER BY event_id"
        ))
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("event_id"),
                r.get::<Option<i64>, _>("duration_ms"),
                r.get::<i64, _>("error_count"),
            )
        })
        .collect()
    }

    async fn flush(pool: &crate::db::DbPool, events: &[&StorableEvent]) -> HashSet<String> {
        let mut tx = pool.begin().await.unwrap();
        let ids = insert_event_rows_bulk(&mut tx, events).await.unwrap();
        tx.commit().await.unwrap();
        ids
    }

    #[tokio::test]
    async fn issue_upsert_rolls_back_with_the_event() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let mut event = plain_event("rb1", 1);
        event.fingerprint = Some("fp-rb".to_string());
        event.tags = vec![("browser".to_string(), "chrome".to_string())];

        let mut tx = crate::db::begin_write(&pool).await.unwrap();
        assert!(insert_event_row(&mut tx, &event).await.unwrap());
        upsert_issue_from_event(&mut tx, &event).await.unwrap();
        tx.rollback().await.unwrap();

        for table in ["events", "issues", "issue_tag_values"] {
            let n: i64 = sqlx::query_scalar(dyn_sql(&format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(n, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn issue_upsert_records_the_user_on_a_new_issue() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let mut event = plain_event("hll1", 1);
        event.fingerprint = Some("fp-hll".to_string());
        event.user_identifier = Some("user-1".to_string());

        let mut tx = crate::db::begin_write(&pool).await.unwrap();
        assert!(insert_event_row(&mut tx, &event).await.unwrap());
        upsert_issue_from_event(&mut tx, &event).await.unwrap();
        tx.commit().await.unwrap();

        let stored: Option<Vec<u8>> = sqlx::query_scalar(sql!(
            "SELECT user_hll FROM issues WHERE project_id = 1 AND fingerprint = 'fp-hll'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.map(|b| b.len()), Some(HLL_REGISTER_COUNT));
    }

    #[tokio::test]
    async fn transactions_store_trace_op_and_status_and_empty_when_absent() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let parsed = |event_id: &str, trace: serde_json::Value| {
            let raw = serde_json::to_vec(&serde_json::json!({
                "type": "transaction",
                "contexts": {"trace": trace},
            }))
            .unwrap();
            let mut e = StorableEvent::new(
                event_id.to_string(),
                ItemType::Transaction,
                raw.clone(),
                1,
                "k".to_string(),
            );
            crate::ingest::envelope::extract_fields_for_test(&raw, &ItemType::Transaction, &mut e);
            e
        };
        let with = parsed(
            "with",
            serde_json::json!({"trace_id": "tr", "op": "http.server", "status": "ok"}),
        );
        let without = parsed("without", serde_json::json!({"trace_id": "tr"}));
        let mut error = plain_event("err", 1);
        error.trace_op = Some("ignored".to_string());
        flush(&pool, &[&with, &without, &error]).await;

        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(sql!(
            "SELECT event_id, trace_op, trace_status FROM events ORDER BY event_id"
        ))
        .fetch_all(&pool)
        .await
        .unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            rows,
            vec![
                ("err".to_string(), None, None),
                ("with".to_string(), s("http.server"), s("ok")),
                ("without".to_string(), s(""), s("")),
            ]
        );
    }

    /// A mixed batch approaching BULK_CHUNK_SIZE must commit, and only the
    /// replays may produce metadata rows — the whole point of the separate table
    /// is that no other item type pays for it.
    #[tokio::test]
    async fn large_mixed_batch_commits_and_only_replays_get_metadata() {
        let pool = crate::queries::test_helpers::open_test_db().await;

        let mut owned: Vec<StorableEvent> = Vec::new();
        for i in 0..BULK_CHUNK_SIZE - 3 {
            owned.push(plain_event(&format!("e{i}"), 1));
        }
        owned.push(replay("r0", 1, 2));
        owned.push(replay("r1", 1, 0));
        owned.push(plain_event("tail", 1));
        let refs: Vec<&StorableEvent> = owned.iter().collect();

        let inserted = flush(&pool, &refs).await;
        assert_eq!(inserted.len(), BULK_CHUNK_SIZE);

        let rows = meta_rows(&pool).await;
        assert_eq!(rows.len(), 2, "one metadata row per replay, and no others");
        assert_eq!(rows[0].0, "r0");
        // 1786290615.471 - 1786290528.918 = 86.553s
        assert_eq!(rows[0].1, Some(86553));
        assert_eq!(rows[0].2, 2);
        assert_eq!(rows[1].2, 0);
    }

    /// The retry path: the writer replays a failed batch once, so a second flush
    /// of the same events must not duplicate metadata or change it.
    #[tokio::test]
    async fn retried_flush_does_not_double_insert_metadata() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let r = replay("r-retry", 1, 3);
        let refs: Vec<&StorableEvent> = vec![&r];

        let first = flush(&pool, &refs).await;
        assert_eq!(first.len(), 1);

        let second = flush(&pool, &refs).await;
        assert!(
            second.is_empty(),
            "the duplicate event is dropped, so no metadata insert is even attempted"
        );

        let rows = meta_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, 3);
    }

    /// `error_count` must come from the payload's own `error_ids`, not from a
    /// query over a separate connection: the referenced error events are not yet
    /// committed when the replay is written.
    #[tokio::test]
    async fn error_count_is_read_from_the_payload_not_the_database() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        // No error events exist at all, yet the count must still be 3.
        let r = replay("r-iso", 1, 3);
        let refs: Vec<&StorableEvent> = vec![&r];
        flush(&pool, &refs).await;

        assert_eq!(meta_rows(&pool).await[0].2, 3);
    }
}
