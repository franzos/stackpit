use std::collections::HashSet;

use anyhow::Result;
use sqlx::Row;

use crate::db::sql;
use crate::filter::rules::{FilterAction, FilterField, FilterOperator};

use super::types::RawFilterRule;

/// Rate limits are stored in an `INTEGER` column, 32 bits wide on Postgres.
const MAX_RATE_LIMIT: u32 = i32::MAX as u32;

fn stored_rate_limit(value: i64) -> u32 {
    value.clamp(0, i64::from(MAX_RATE_LIMIT)) as u32
}

// --- Generic helpers for simple (id, value) filter tables ---

/// Read `(id, value_col)` pairs for a project, ordered by id.
///
/// `table`/`value_col` are always hardcoded `&'static str` literals at the call
/// sites -- no injection surface -- but the SQL is built dynamically, so it goes
/// through `translate_sql` rather than `sql!`.
async fn list_two_col(
    pool: &crate::db::DbPool,
    table: &'static str,
    value_col: &'static str,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    let query = format!("SELECT id, {value_col} FROM {table} WHERE project_id = ?1 ORDER BY id");
    let rows = sqlx::query(crate::db::dyn_sql(&query))
        .bind(project_id as i64)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get::<i64, _>(0), r.get::<String, _>(1)))
        .collect())
}

/// Delete a row by id, scoped to a project. Returns rows affected (0 if not found or wrong project).
async fn delete_by_id_and_project(
    pool: &crate::db::DbPool,
    table: &'static str,
    id: i64,
    project_id: u64,
) -> Result<u64> {
    let query = format!("DELETE FROM {table} WHERE id = ?1 AND project_id = ?2");
    let result = sqlx::query(crate::db::dyn_sql(&query))
        .bind(id)
        .bind(project_id as i64)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

// --- Read queries ---

pub async fn list_message_filters(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    list_two_col(pool, "message_filters", "pattern", project_id).await
}

pub async fn list_environment_filters(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    list_two_col(pool, "environment_filters", "environment", project_id).await
}

pub async fn list_release_filters(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    list_two_col(pool, "release_filters", "pattern", project_id).await
}

pub async fn list_user_agent_filters(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    list_two_col(pool, "user_agent_filters", "pattern", project_id).await
}

pub async fn list_filter_rules(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<RawFilterRule>> {
    let rows = sqlx::query(sql!(
        "SELECT id, field, operator, value, action, sample_rate, priority
         FROM filter_rules WHERE project_id = ?1 AND enabled = TRUE
         ORDER BY priority DESC, id"
    ))
    .bind(project_id as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| RawFilterRule {
            id: r.get::<i64, _>(0),
            field: r.get::<String, _>(1),
            operator: r.get::<String, _>(2),
            value: r.get::<String, _>(3),
            action: r.get::<String, _>(4),
            sample_rate: r.get::<Option<f64>, _>(5),
            priority: r.get::<i32, _>(6),
        })
        .collect())
}

pub async fn list_ip_blocks(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(i64, String)>> {
    list_two_col(pool, "ip_blocklist", "cidr", project_id).await
}

/// Which inbound filters are turned on for a project.
pub async fn get_inbound_filters(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<HashSet<String>> {
    let rows = sqlx::query(sql!(
        "SELECT filter_id FROM inbound_filters WHERE project_id = ?1 AND enabled = TRUE"
    ))
    .bind(project_id as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(|r| r.get::<String, _>(0)).collect())
}

/// Project-level rate limit, or 0 if none is configured.
pub async fn get_rate_limit(pool: &crate::db::DbPool, project_id: u64) -> Result<u32> {
    let row = sqlx::query(sql!(
        "SELECT CAST(max_events_per_minute AS BIGINT) FROM rate_limits WHERE project_id = ?1 AND public_key = ''"
    ))
    .bind(project_id as i64)
    .fetch_optional(pool)
    .await?;
    Ok(row.map_or(0, |r| stored_rate_limit(r.get(0))))
}

/// Check if a fingerprint has been explicitly discarded in a project.
pub async fn is_fingerprint_discarded(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
) -> Result<bool> {
    let row = sqlx::query(sql!(
        "SELECT COUNT(*) FROM discarded_fingerprints WHERE project_id = ?1 AND fingerprint = ?2"
    ))
    .bind(project_id as i64)
    .bind(fingerprint)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.get::<i64, _>(0) > 0).unwrap_or(false))
}

/// Discard stats from the last 7 days, grouped by date and reason.
pub async fn list_discard_stats(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<(String, String, u64)>> {
    #[cfg(feature = "sqlite")]
    let query = sql!(
        "SELECT date, reason, CAST(SUM(count) AS BIGINT) FROM discard_stats
         WHERE project_id = ?1 AND date >= date('now', '-7 days')
         GROUP BY date, reason ORDER BY date DESC, reason"
    );
    #[cfg(not(feature = "sqlite"))]
    let query = sql!(
        "SELECT date, reason, CAST(SUM(count) AS BIGINT) FROM discard_stats
         WHERE project_id = ?1 AND date >= (CURRENT_DATE - 7)::text
         GROUP BY date, reason ORDER BY date DESC, reason"
    );

    let rows = sqlx::query(query)
        .bind(project_id as i64)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>(0),
                r.get::<String, _>(1),
                r.get::<i64, _>(2) as u64,
            )
        })
        .collect())
}

// --- Write operations ---

pub async fn discard_fingerprint(
    pool: &crate::db::DbPool,
    fingerprint: &str,
    project_id: u64,
) -> Result<()> {
    let query = sql!("INSERT INTO discarded_fingerprints (fingerprint, project_id) VALUES (?1, ?2) ON CONFLICT (project_id, fingerprint) DO NOTHING");

    sqlx::query(query)
        .bind(fingerprint)
        .bind(project_id as i64)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn undiscard_fingerprint(
    pool: &crate::db::DbPool,
    project_id: u64,
    fingerprint: &str,
) -> Result<()> {
    sqlx::query(sql!(
        "DELETE FROM discarded_fingerprints WHERE project_id = ?1 AND fingerprint = ?2"
    ))
    .bind(project_id as i64)
    .bind(fingerprint)
    .execute(pool)
    .await?;
    Ok(())
}

// -- Inbound filters -------------------------------------------------------

pub async fn set_inbound_filter(
    pool: &crate::db::DbPool,
    project_id: u64,
    filter_id: &str,
    enabled: bool,
) -> Result<()> {
    sqlx::query(sql!(
        "INSERT INTO inbound_filters (project_id, filter_id, enabled) VALUES (?1, ?2, ?3)
         ON CONFLICT(project_id, filter_id) DO UPDATE SET enabled = excluded.enabled"
    ))
    .bind(project_id as i64)
    .bind(filter_id)
    .bind(enabled)
    .execute(pool)
    .await?;
    Ok(())
}

// -- Message filters -------------------------------------------------------

pub async fn create_message_filter(
    pool: &crate::db::DbPool,
    project_id: u64,
    pattern: &str,
) -> Result<()> {
    sqlx::query(sql!(
        "INSERT INTO message_filters (project_id, pattern) VALUES (?1, ?2)"
    ))
    .bind(project_id as i64)
    .bind(pattern)
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_message_filter(
    pool: &crate::db::DbPool,
    id: i64,
    project_id: u64,
) -> Result<u64> {
    delete_by_id_and_project(pool, "message_filters", id, project_id).await
}

// -- Rate limits -----------------------------------------------------------

pub async fn set_rate_limit(
    pool: &crate::db::DbPool,
    project_id: u64,
    public_key: Option<&str>,
    max_events_per_minute: u32,
) -> Result<()> {
    if max_events_per_minute > MAX_RATE_LIMIT {
        anyhow::bail!("rate limit must be at most {MAX_RATE_LIMIT} events per minute");
    }
    sqlx::query(
        sql!("INSERT INTO rate_limits (project_id, public_key, max_events_per_minute) VALUES (?1, ?2, ?3)
         ON CONFLICT(project_id, public_key) DO UPDATE SET max_events_per_minute = excluded.max_events_per_minute"),
    )
    .bind(project_id as i64)
    .bind(public_key.unwrap_or(""))
    .bind(max_events_per_minute as i64)
    .execute(pool)
    .await?;
    Ok(())
}

// -- Environment filters ---------------------------------------------------

pub async fn add_environment_filter(
    pool: &crate::db::DbPool,
    project_id: u64,
    environment: &str,
) -> Result<()> {
    let query = sql!("INSERT INTO environment_filters (project_id, environment) VALUES (?1, ?2) ON CONFLICT (project_id, environment) DO NOTHING");

    sqlx::query(query)
        .bind(project_id as i64)
        .bind(environment)
        .execute(pool)
        .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_environment_filter(
    pool: &crate::db::DbPool,
    id: i64,
    project_id: u64,
) -> Result<u64> {
    delete_by_id_and_project(pool, "environment_filters", id, project_id).await
}

// -- Release filters -------------------------------------------------------

pub async fn add_release_filter(
    pool: &crate::db::DbPool,
    project_id: u64,
    pattern: &str,
) -> Result<()> {
    let query = sql!("INSERT INTO release_filters (project_id, pattern) VALUES (?1, ?2) ON CONFLICT (project_id, pattern) DO NOTHING");

    sqlx::query(query)
        .bind(project_id as i64)
        .bind(pattern)
        .execute(pool)
        .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_release_filter(
    pool: &crate::db::DbPool,
    id: i64,
    project_id: u64,
) -> Result<u64> {
    delete_by_id_and_project(pool, "release_filters", id, project_id).await
}

// -- User-agent filters ----------------------------------------------------

pub async fn add_user_agent_filter(
    pool: &crate::db::DbPool,
    project_id: u64,
    pattern: &str,
) -> Result<()> {
    let query = sql!("INSERT INTO user_agent_filters (project_id, pattern) VALUES (?1, ?2) ON CONFLICT (project_id, pattern) DO NOTHING");

    sqlx::query(query)
        .bind(project_id as i64)
        .bind(pattern)
        .execute(pool)
        .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_user_agent_filter(
    pool: &crate::db::DbPool,
    id: i64,
    project_id: u64,
) -> Result<u64> {
    delete_by_id_and_project(pool, "user_agent_filters", id, project_id).await
}

// -- Filter rules ----------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn create_filter_rule(
    pool: &crate::db::DbPool,
    project_id: u64,
    field: &str,
    operator: &str,
    value: &str,
    action: &str,
    sample_rate: Option<f64>,
    priority: i32,
) -> Result<()> {
    if !FilterField::is_valid(field) {
        anyhow::bail!("unknown filter field '{field}'");
    }
    if !FilterOperator::is_valid(operator) {
        anyhow::bail!("unknown filter operator '{operator}'");
    }
    if !FilterAction::is_valid(action) {
        anyhow::bail!("unknown filter action '{action}'");
    }
    sqlx::query(
        sql!("INSERT INTO filter_rules (project_id, field, operator, value, action, sample_rate, priority)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
    )
    .bind(project_id as i64)
    .bind(field)
    .bind(operator)
    .bind(value)
    .bind(action)
    .bind(sample_rate)
    .bind(priority)
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_filter_rule(pool: &crate::db::DbPool, id: i64, project_id: u64) -> Result<u64> {
    delete_by_id_and_project(pool, "filter_rules", id, project_id).await
}

// -- IP blocklist ----------------------------------------------------------

pub async fn add_ip_block(pool: &crate::db::DbPool, project_id: u64, cidr: &str) -> Result<()> {
    let query = sql!("INSERT INTO ip_blocklist (project_id, cidr) VALUES (?1, ?2) ON CONFLICT (project_id, cidr) DO NOTHING");

    sqlx::query(query)
        .bind(project_id as i64)
        .bind(cidr)
        .execute(pool)
        .await?;
    Ok(())
}

/// Returns 0 if not found or id belongs to a different project.
pub async fn delete_ip_block(pool: &crate::db::DbPool, id: i64, project_id: u64) -> Result<u64> {
    delete_by_id_and_project(pool, "ip_blocklist", id, project_id).await
}

// -- Bulk filter data loading (used by FilterEngine) -----------------------

/// Load the full filter dataset, parsed into domain types (one query per filter tier).
pub async fn load_filter_data(pool: &crate::db::DbPool) -> Result<crate::filter::FilterData> {
    use crate::filter::cidr::CidrBlock;
    use crate::filter::rules::{FilterAction, FilterField, FilterOperator, FilterRule};

    let mut data = crate::filter::FilterData::default();

    // Tier 1: discarded fingerprints -- cheapest check, bail early
    {
        let rows = sqlx::query(sql!(
            "SELECT project_id, fingerprint FROM discarded_fingerprints"
        ))
        .fetch_all(pool)
        .await?;
        for row in &rows {
            data.discarded
                .insert((row.get::<i64, _>(0) as u64, row.get::<String, _>(1)));
        }
    }

    // Tier 1: inbound filters
    {
        let rows = sqlx::query(sql!(
            "SELECT project_id, filter_id FROM inbound_filters WHERE enabled = TRUE"
        ))
        .fetch_all(pool)
        .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let fid = row.get::<String, _>(1);
            data.inbound_filters.entry(pid).or_default().insert(fid);
        }
    }

    // Tier 1: message filters -- pre-lowercased so glob matching doesn't allocate
    {
        let rows = sqlx::query(sql!("SELECT project_id, pattern FROM message_filters"))
            .fetch_all(pool)
            .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let pat = row.get::<String, _>(1);
            data.message_filters
                .entry(pid)
                .or_default()
                .push(pat.to_lowercase());
        }
    }

    // Tier 2: rate limits
    {
        let rows = sqlx::query(
            sql!("SELECT project_id, public_key, CAST(max_events_per_minute AS BIGINT) FROM rate_limits WHERE max_events_per_minute > 0"),
        )
        .fetch_all(pool)
        .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let pkey = row.get::<Option<String>, _>(1);
            let limit = stored_rate_limit(row.get(2));
            let key = match pkey {
                Some(k) if !k.is_empty() => format!("key:{k}"),
                _ => format!("project:{pid}"),
            };
            data.rate_limits.insert(key, limit);
        }
    }

    // Tier 2: excluded environments
    {
        let rows = sqlx::query(sql!(
            "SELECT project_id, environment FROM environment_filters"
        ))
        .fetch_all(pool)
        .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let env = row.get::<String, _>(1);
            data.excluded_environments
                .entry(pid)
                .or_default()
                .insert(env);
        }
    }

    // Tier 2: release filters -- pre-lowercased, same reason as message filters
    {
        let rows = sqlx::query(sql!("SELECT project_id, pattern FROM release_filters"))
            .fetch_all(pool)
            .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let pat = row.get::<String, _>(1);
            data.release_filters
                .entry(pid)
                .or_default()
                .push(pat.to_lowercase());
        }
    }

    // Tier 2: user-agent filters -- also pre-lowercased
    {
        let rows = sqlx::query(sql!("SELECT project_id, pattern FROM user_agent_filters"))
            .fetch_all(pool)
            .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let pat = row.get::<String, _>(1);
            data.ua_filters
                .entry(pid)
                .or_default()
                .push(pat.to_lowercase());
        }
    }

    // Tier 3: filter rules -- parsed into proper domain types
    {
        let rows = sqlx::query(sql!(
            "SELECT id, project_id, field, operator, value, action, sample_rate, priority
             FROM filter_rules WHERE enabled = TRUE ORDER BY priority DESC"
        ))
        .fetch_all(pool)
        .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(1) as u64;
            let field = row.get::<String, _>(2);
            let operator = row.get::<String, _>(3);
            let value = row.get::<String, _>(4);
            let action = row.get::<String, _>(5);
            let sample_rate = row.get::<Option<f64>, _>(6);

            let parsed_field = match FilterField::parse(&field) {
                Some(f) => f,
                None => {
                    tracing::error!(
                        "ignoring filter rule with unknown field '{field}' in project {pid}"
                    );
                    continue;
                }
            };
            let parsed_op = match FilterOperator::parse(&operator) {
                Some(o) => o,
                None => {
                    tracing::error!(
                        "ignoring filter rule with unknown operator '{operator}' in project {pid}"
                    );
                    continue;
                }
            };
            let parsed_action = match FilterAction::parse(&action) {
                Some(a) => a,
                None => {
                    tracing::error!(
                        "ignoring filter rule with unknown action '{action}' in project {pid}"
                    );
                    continue;
                }
            };
            let rule = FilterRule {
                field: parsed_field,
                operator: parsed_op,
                value,
                action: parsed_action,
                sample_rate,
            };
            data.filter_rules.entry(pid).or_default().push(rule);
        }
    }

    // Tier 3: IP blocklist -- parse CIDR strings, skip invalid ones
    {
        let rows = sqlx::query(sql!("SELECT project_id, cidr FROM ip_blocklist"))
            .fetch_all(pool)
            .await?;
        for row in &rows {
            let pid = row.get::<i64, _>(0) as u64;
            let cidr_str = row.get::<String, _>(1);
            match CidrBlock::parse(&cidr_str) {
                Some(block) => data.ip_blocklist.entry(pid).or_default().push(block),
                None => tracing::warn!("ignoring invalid CIDR entry: {cidr_str}"),
            }
        }
    }

    Ok(data)
}

/// Bump the discard stats counter for a given reason + date.
pub async fn upsert_discard_stats(
    pool: &crate::db::DbPool,
    project_id: u64,
    reason: &str,
    rule_id: Option<i64>,
    date: &str,
    count: u64,
) -> anyhow::Result<()> {
    sqlx::query(sql!(
        "INSERT INTO discard_stats (project_id, reason, rule_id, date, count)
         VALUES (?1, ?2, COALESCE(?3, 0), ?4, ?5)
         ON CONFLICT(project_id, reason, rule_id, date)
         DO UPDATE SET count = discard_stats.count + excluded.count"
    ))
    .bind(project_id as i64)
    .bind(reason)
    .bind(rule_id)
    .bind(date)
    .bind(count as i64)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::test_helpers::open_test_db;

    // Verify cross-project delete returns 0 rows affected (the id belongs to a different project).
    #[tokio::test]
    async fn delete_message_filter_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        create_message_filter(&pool, 1, "bad-pattern")
            .await
            .unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM message_filters WHERE project_id = 1 AND pattern = 'bad-pattern'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let rows = delete_message_filter(&pool, id, 2).await.unwrap();
        assert_eq!(rows, 0, "cross-project delete must affect 0 rows");
        let rows = delete_message_filter(&pool, id, 1).await.unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn delete_environment_filter_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        add_environment_filter(&pool, 1, "staging").await.unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM environment_filters WHERE project_id = 1 AND environment = 'staging'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(delete_environment_filter(&pool, id, 2).await.unwrap(), 0);
        assert_eq!(delete_environment_filter(&pool, id, 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn delete_release_filter_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        add_release_filter(&pool, 1, "1.0.*").await.unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM release_filters WHERE project_id = 1 AND pattern = '1.0.*'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(delete_release_filter(&pool, id, 2).await.unwrap(), 0);
        assert_eq!(delete_release_filter(&pool, id, 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn delete_user_agent_filter_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        add_user_agent_filter(&pool, 1, "Googlebot").await.unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM user_agent_filters WHERE project_id = 1 AND pattern = 'Googlebot'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(delete_user_agent_filter(&pool, id, 2).await.unwrap(), 0);
        assert_eq!(delete_user_agent_filter(&pool, id, 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn delete_filter_rule_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        create_filter_rule(&pool, 1, "level", "equals", "fatal", "drop", None, 0)
            .await
            .unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM filter_rules WHERE project_id = 1 AND value = 'fatal'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(delete_filter_rule(&pool, id, 2).await.unwrap(), 0);
        assert_eq!(delete_filter_rule(&pool, id, 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn delete_ip_block_cross_project_affects_zero_rows() {
        let pool = open_test_db().await;
        add_ip_block(&pool, 1, "10.0.0.1/32").await.unwrap();
        let id: i64 = sqlx::query(sql!(
            "SELECT id FROM ip_blocklist WHERE project_id = 1 AND cidr = '10.0.0.1/32'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(delete_ip_block(&pool, id, 2).await.unwrap(), 0);
        assert_eq!(delete_ip_block(&pool, id, 1).await.unwrap(), 1);
    }

    // Guards the NULL-sentinel upsert regression: project-level limits use '' so
    // ON CONFLICT(project_id, public_key) actually fires instead of inserting dupes.
    #[tokio::test]
    async fn set_rate_limit_updates_in_place() {
        let pool = open_test_db().await;
        let project_id = 1u64;

        set_rate_limit(&pool, project_id, None, 10).await.unwrap();
        assert_eq!(get_rate_limit(&pool, project_id).await.unwrap(), 10);

        set_rate_limit(&pool, project_id, None, 5).await.unwrap();
        assert_eq!(get_rate_limit(&pool, project_id).await.unwrap(), 5);

        let count: i64 = sqlx::query(sql!(
            "SELECT COUNT(*) FROM rate_limits WHERE project_id = ?1 AND public_key = ''"
        ))
        .bind(project_id as i64)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get::<i64, _>(0);
        assert_eq!(count, 1);

        set_rate_limit(&pool, project_id, None, 0).await.unwrap();
        assert_eq!(get_rate_limit(&pool, project_id).await.unwrap(), 0);
    }

    // Postgres can't store a value this large in the column.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn stored_oversized_rate_limit_loads_clamped() {
        let pool = open_test_db().await;
        sqlx::query(sql!(
            "INSERT INTO rate_limits (project_id, public_key, max_events_per_minute)
             VALUES (1, '', 4294967295)"
        ))
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(get_rate_limit(&pool, 1).await.unwrap(), i32::MAX as u32);
        let data = load_filter_data(&pool).await.unwrap();
        assert_eq!(data.rate_limits["project:1"], i32::MAX as u32);
    }

    #[tokio::test]
    async fn discard_stats_list_a_dropped_event() {
        let pool = open_test_db().await;
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        for rule_id in [None, Some(1)] {
            upsert_discard_stats(&pool, 1, "rate_limit", rule_id, &today, 1)
                .await
                .unwrap();
        }

        assert_eq!(
            list_discard_stats(&pool, 1).await.unwrap(),
            vec![(today, "rate_limit".to_string(), 2)]
        );
    }

    #[tokio::test]
    async fn discard_stats_cover_seven_days() {
        let pool = open_test_db().await;
        let day = |ago| {
            (chrono::Utc::now() - chrono::Duration::days(ago))
                .format("%Y-%m-%d")
                .to_string()
        };
        for ago in [7, 8] {
            upsert_discard_stats(&pool, 1, "rate_limit", None, &day(ago), 1)
                .await
                .unwrap();
        }

        assert_eq!(
            list_discard_stats(&pool, 1).await.unwrap(),
            vec![(day(7), "rate_limit".to_string(), 1)]
        );
    }

    #[tokio::test]
    async fn discard_in_one_project_does_not_hide_the_same_fingerprint_in_another() {
        let pool = open_test_db().await;

        discard_fingerprint(&pool, "fp-shared", 1).await.unwrap();
        assert!(is_fingerprint_discarded(&pool, 1, "fp-shared")
            .await
            .unwrap());
        assert!(!is_fingerprint_discarded(&pool, 2, "fp-shared")
            .await
            .unwrap());

        discard_fingerprint(&pool, "fp-shared", 2).await.unwrap();
        let data = load_filter_data(&pool).await.unwrap();
        assert!(data.discarded.contains(&(1, "fp-shared".to_string())));
        assert!(data.discarded.contains(&(2, "fp-shared".to_string())));

        undiscard_fingerprint(&pool, 1, "fp-shared").await.unwrap();
        assert!(!is_fingerprint_discarded(&pool, 1, "fp-shared")
            .await
            .unwrap());
        assert!(is_fingerprint_discarded(&pool, 2, "fp-shared")
            .await
            .unwrap());
    }
}
