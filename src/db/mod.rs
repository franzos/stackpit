#[cfg(not(any(feature = "sqlite", feature = "postgres")))]
compile_error!("At least one database backend feature must be enabled: `sqlite` or `postgres`");

#[cfg(all(feature = "sqlite", feature = "postgres"))]
compile_error!("`sqlite` and `postgres` are mutually exclusive; enable exactly one");

pub mod pool;

#[cfg(any(feature = "sqlite", test))]
use anyhow::Result;

pub(crate) use pool::begin_write;
#[cfg(test)]
pub use pool::run_migrations_to;
pub use pool::{
    create_migration_pool, restore_journal_mode, run_migrations, run_migrations_unchecked, Db,
    DbPool, DbRow,
};
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use pool::{hold_write_lock, two_writer_pools};

use sqlx::Row;

/// Conveniences over the two recurring row-mapping idioms in the query mappers.
pub(crate) trait DbRowExt {
    /// `get::<i64, _>(col) as u64` for id/count columns stored as `i64`.
    fn get_u64(&self, col: &str) -> u64;
    /// `get::<Option<String>, _>(col)` for nullable text columns.
    fn get_opt_string(&self, col: &str) -> Option<String>;
}

impl DbRowExt for DbRow {
    fn get_u64(&self, col: &str) -> u64 {
        self.get::<i64, _>(col) as u64
    }

    fn get_opt_string(&self, col: &str) -> Option<String> {
        self.get::<Option<String>, _>(col)
    }
}

/// Translate a static SQL string's ?N placeholders to $N for PostgreSQL.
/// For SQLite this is a zero-cost pass-through.
///
/// Usage: `sqlx::query(sql!("SELECT ?1, ?2")).bind(a).bind(b)`
#[cfg(feature = "sqlite")]
macro_rules! sql {
    ($s:literal $(,)?) => {
        $s
    };
}

#[cfg(not(feature = "sqlite"))]
macro_rules! sql {
    ($s:literal $(,)?) => {{
        // Rewritten once per call site, then cached.
        static __SQL: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| $crate::db::rewrite_placeholders($s));
        __SQL.as_str()
    }};
}

pub(crate) use sql;

/// Shared `?N → $N` rewrite. Single source of truth for both `sql!` and
/// `translate_sql`. Only called on the PostgreSQL build.
#[cfg(not(feature = "sqlite"))]
pub(crate) fn rewrite_placeholders(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '?' && chars.peek().is_some_and(char::is_ascii_digit) {
            result.push('$');
        } else {
            result.push(c);
        }
    }
    result
}

/// Runtime variant of `sql!` for dynamically built SQL strings (e.g. from format!).
#[cfg(feature = "sqlite")]
#[inline(always)]
pub fn translate_sql(s: &str) -> std::borrow::Cow<'_, str> {
    std::borrow::Cow::Borrowed(s)
}

#[cfg(not(feature = "sqlite"))]
pub fn translate_sql(s: &str) -> std::borrow::Cow<'_, str> {
    let needs_translate = s
        .as_bytes()
        .windows(2)
        .any(|w| w[0] == b'?' && w[1].is_ascii_digit());
    if needs_translate {
        std::borrow::Cow::Owned(rewrite_placeholders(s))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// `translate_sql` plus sqlx 0.9's `SqlSafeStr` assertion, so the "this string
/// is not attacker-shaped" claim lives in one place instead of at every
/// `format!`ed call site. Callers must only interpolate `&'static str`
/// fragments or server-computed integers; every caller-supplied value is bound.
pub fn dyn_sql(s: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(translate_sql(s).into_owned())
}

/// Two-argument scalar min/max for upsert conflict clauses.
#[cfg(feature = "sqlite")]
pub(crate) const MIN_FN: &str = "MIN";
#[cfg(feature = "sqlite")]
pub(crate) const MAX_FN: &str = "MAX";
#[cfg(not(feature = "sqlite"))]
pub(crate) const MIN_FN: &str = "LEAST";
#[cfg(not(feature = "sqlite"))]
pub(crate) const MAX_FN: &str = "GREATEST";

/// Upsert addition `table.col + excluded.col` that stops at `i64::MAX` instead of
/// overflowing. Assumes `excluded.col` is non-negative.
pub(crate) fn sat_add(table: &str, col: &str) -> String {
    format!(
        "CASE WHEN {table}.{col} > 9223372036854775807 - excluded.{col} \
         THEN 9223372036854775807 ELSE {table}.{col} + excluded.{col} END"
    )
}

#[cfg(feature = "postgres")]
pub use pool::create_bg_pool;
#[cfg(feature = "postgres")]
pub use pool::create_ingest_pool;
pub use pool::create_read_pool as create_pool;
pub use pool::create_write_pool as create_writer_pool;

/// Rows sampled per index by the periodic ANALYZE. Per-value estimates stop
/// near this limit; on a 2.5M-row events table 100k keeps them within 3x and
/// still analyses every table in about 2.5 s from a cold cache.
#[cfg(feature = "sqlite")]
pub const SQLITE_ANALYSIS_LIMIT: u32 = 100_000;

/// Refresh the query planner's statistics.
///
/// With no `sqlite_stat1` the planner scores an index by how many constraints
/// it satisfies, so a lookup keyed on a correlated column loses to a wider
/// index whose leading columns are bound to constants -- and a page that should
/// seek once per row scans instead. A plain ANALYZE still counts every index
/// page under the write lock, which on a cold cache blocks writers for minutes.
/// `optimize` re-analyses every index of a table in one write transaction when
/// its row count drifted or one index has no statistics, so indexes without
/// statistics are analysed one at a time first (0x10000 checks every table, as
/// for a long-lived connection).
/// Everything runs on one connection: the limit is per-connection state.
#[cfg(feature = "sqlite")]
pub async fn sqlite_analyze(pool: &DbPool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    sqlx::query(dyn_sql(&format!(
        "PRAGMA analysis_limit={SQLITE_ANALYSIS_LIMIT}"
    )))
    .execute(&mut *conn)
    .await?;
    // Creates sqlite_stat1 on a database that was never analysed.
    sqlx::query("ANALYZE sqlite_schema")
        .execute(&mut *conn)
        .await?;
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type = 'index'
         AND name NOT IN (SELECT idx FROM sqlite_stat1 WHERE idx IS NOT NULL)",
    )
    .fetch_all(&mut *conn)
    .await?;
    for name in missing {
        let started = std::time::Instant::now();
        // `name` comes from sqlite_schema, not caller input.
        sqlx::query(dyn_sql(&format!("ANALYZE \"{name}\"")))
            .execute(&mut *conn)
            .await?;
        if started.elapsed() >= std::time::Duration::from_millis(100) {
            crate::queries::retention::pause().await;
        }
    }
    sqlx::query("PRAGMA optimize=0x10002")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Run a PRAGMA on a SQLite pool. No-op for PostgreSQL.
#[cfg(feature = "sqlite")]
pub async fn sqlite_pragma(pool: &DbPool, pragma: &'static str) -> Result<()> {
    sqlx::query(pragma).execute(pool).await?;
    Ok(())
}

/// Fetch a single raw event row by ID. Test-only helper.
#[cfg(test)]
pub(crate) async fn get_event(pool: &DbPool, event_id: &str) -> Result<Option<EventRow>> {
    let row = sqlx::query(sql!(
        "SELECT event_id, item_type, project_id, timestamp, level, title, release, environment, received_at
         FROM events WHERE event_id = ?1",
    ))
    .bind(event_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|row| EventRow {
        event_id: row.get("event_id"),
        item_type: row.get("item_type"),
        project_id: row.get::<i64, _>("project_id") as u64,
        timestamp: row.get("timestamp"),
        level: row.get("level"),
        title: row.get("title"),
        release: row.get("release"),
        environment: row.get("environment"),
        received_at: row.get("received_at"),
    }))
}

#[cfg(test)]
pub(crate) struct EventRow {
    pub event_id: String,
    #[allow(dead_code)]
    pub item_type: String,
    pub project_id: u64,
    #[allow(dead_code)]
    pub timestamp: i64,
    #[allow(dead_code)]
    pub level: Option<String>,
    pub title: Option<String>,
    #[allow(dead_code)]
    pub release: Option<String>,
    #[allow(dead_code)]
    pub environment: Option<String>,
    #[allow(dead_code)]
    pub received_at: i64,
}

#[cfg(any(test, feature = "integration-tests"))]
pub async fn open_test_pool() -> DbPool {
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    let url = "sqlite::memory:";

    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    let url_owned = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://stackpit:stackpit@localhost:5432/stackpit_test".into());
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    let url = url_owned.as_str();

    let pool = pool::create_write_pool(url).await.unwrap();
    pool::run_migrations(&pool).await.unwrap();

    // Postgres tests share a real database; TRUNCATE CASCADE clears it between
    // tests. The table list is derived from the live schema so a newly added
    // table can't silently leak state. Exclude `_sqlx_migrations` so migration
    // state survives the wipe.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT tablename FROM pg_catalog.pg_tables \
             WHERE schemaname = 'public' AND tablename <> '_sqlx_migrations'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        if !tables.is_empty() {
            let list = tables
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            // `list` is quoted table names straight out of pg_catalog, not caller input.
            sqlx::query(dyn_sql(&format!("TRUNCATE {list} CASCADE")))
                .execute(&pool)
                .await
                .unwrap();

            // TRUNCATE wiped the migration-seeded default org; restore it so the
            // production invariant (org 1 always exists) holds in tests too.
            sqlx::query(
                "INSERT INTO organizations (org_id, slug, name) VALUES (1, '__system__', 'Unassigned') \
                 ON CONFLICT (org_id) DO NOTHING",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
    }

    pool
}

#[cfg(all(test, not(feature = "sqlite")))]
mod rewrite_tests {
    use super::rewrite_placeholders;

    #[test]
    fn rewrites_numbered_placeholders() {
        assert_eq!(
            rewrite_placeholders("SELECT ?1, ?2 FROM t WHERE a = ?10"),
            "SELECT $1, $2 FROM t WHERE a = $10"
        );
    }

    #[test]
    fn leaves_bare_question_marks_alone() {
        assert_eq!(
            rewrite_placeholders("SELECT '?' FROM t WHERE a LIKE '?x'"),
            "SELECT '?' FROM t WHERE a LIKE '?x'"
        );
    }

    #[test]
    fn non_ascii_passes_through_unchanged() {
        assert_eq!(
            rewrite_placeholders("SELECT ?1 FROM t WHERE title = 'überraschung 日本語 ✓'"),
            "SELECT $1 FROM t WHERE title = 'überraschung 日本語 ✓'"
        );
    }

    #[test]
    fn non_ascii_directly_before_placeholder() {
        assert_eq!(rewrite_placeholders("'é'?1"), "'é'$1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Resolved;
    use crate::queries::retention::run_sweep;

    async fn setup() -> DbPool {
        open_test_pool().await
    }

    async fn insert_test_event(pool: &DbPool, event_id: &str, project_id: i64, timestamp: i64) {
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, level, title, received_at, monitor_slug, session_status, parent_event_id)
             VALUES (?1, 'event', ?2, 'testkey', ?3, 'error', 'test title', ?3, NULL, NULL, NULL)",
        ))
        .bind(event_id)
        .bind(project_id)
        .bind(timestamp)
        .execute(pool)
        .await
        .unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_analyze_replaces_stale_per_type_estimates() {
        let pool = setup().await;
        let indexes: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_index_list('events') WHERE partial = 0")
                .fetch_all(&pool)
                .await
                .unwrap();
        let stale: Vec<_> = indexes
            .iter()
            .map(|name| ("events", name.as_str(), "10 10 10 1"))
            .collect();
        crate::queries::test_helpers::seed_sqlite_stat1(&pool, &stale).await;
        // 3 types x 20000 rows: past optimize's drift threshold, and past a 400-row sample.
        sqlx::query(
            "WITH RECURSIVE seq(x) AS (SELECT 0 UNION ALL SELECT x + 1 FROM seq WHERE x < 59999)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at)
             SELECT 'e-' || x, CASE x % 3 WHEN 0 THEN 'event' WHEN 1 THEN 'transaction' ELSE 'session' END,
                    1, 'testkey', 1000 + x, 1000 + x
             FROM seq",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlite_analyze(&pool).await.unwrap();

        let stat: String = sqlx::query_scalar(
            "SELECT stat FROM sqlite_stat1 WHERE idx = 'idx_events_project_type_time'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let per_type: u64 = stat.split(' ').nth(2).unwrap().parse().unwrap();
        assert!((2_000..=200_000).contains(&per_type), "stat1 = {stat:?}");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_analyze_of_a_new_index_leaves_the_others_alone() {
        async fn stat(pool: &DbPool, idx: &str) -> Option<String> {
            sqlx::query_scalar("SELECT stat FROM sqlite_stat1 WHERE idx = ?1")
                .bind(idx)
                .fetch_optional(pool)
                .await
                .unwrap()
        }

        let pool = setup().await;
        sqlx::query(
            "WITH RECURSIVE seq(x) AS (SELECT 0 UNION ALL SELECT x + 1 FROM seq WHERE x < 999)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at)
             SELECT 'e-' || x, 'event', 1, 'testkey', x, x FROM seq",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlite_analyze(&pool).await.unwrap();

        sqlx::query("UPDATE sqlite_stat1 SET stat = '1000 7' WHERE idx = 'idx_events_received'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE INDEX test_new_index ON events (level, received_at)")
            .execute(&pool)
            .await
            .unwrap();
        sqlite_analyze(&pool).await.unwrap();

        assert!(stat(&pool, "test_new_index").await.is_some());
        assert_eq!(
            stat(&pool, "idx_events_received").await.as_deref(),
            Some("1000 7")
        );
    }

    /// Every table the migrations are expected to leave live after a fresh
    /// `run_migrations`. Asserted individually rather than by count so adding a
    /// table can't pass on a stale magic number, and a missing one names itself.
    /// Cross-tree parity (sqlite vs postgres) is covered by `tests/migration_parity.rs`.
    #[cfg(feature = "sqlite")]
    const EXPECTED_TABLES: &[&str] = &[
        "events",
        "logs",
        "attachments",
        "issues",
        "project_repos",
        "releases",
        "sync_state",
        "organizations",
        "projects",
        "issue_tag_values",
        "project_keys",
        "discarded_fingerprints",
        "inbound_filters",
        "message_filters",
        "rate_limits",
        "environment_filters",
        "release_filters",
        "user_agent_filters",
        "filter_rules",
        "ip_blocklist",
        "discard_stats",
        "integrations",
        "project_integrations",
        "alert_rules",
        "alert_state",
        "digest_schedules",
        "spans",
        "metrics",
        "sourcemaps",
        "upload_chunks",
        "api_keys",
        "users",
        "oidc_grants",
        "oidc_revocations",
        "oidc_logout_jti",
        "transaction_metrics",
        "session_aggregates",
        "organization_members",
        "invites",
        "project_retention",
        "event_payloads",
        "client_report_outcomes",
    ];

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn open_creates_schema() {
        let pool = setup().await;
        let present: std::collections::HashSet<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(&pool)
                .await
                .unwrap()
                .into_iter()
                .collect();

        for table in EXPECTED_TABLES {
            assert!(
                present.contains(*table),
                "migrations did not create expected table `{table}`"
            );
        }
    }

    #[tokio::test]
    async fn get_event_found() {
        let pool = setup().await;
        insert_test_event(&pool, "abc", 1, 100).await;

        let event = get_event(&pool, "abc").await.unwrap().unwrap();
        assert_eq!(event.event_id, "abc");
        assert_eq!(event.project_id, 1);
        assert_eq!(event.title.as_deref(), Some("test title"));
    }

    #[tokio::test]
    async fn get_event_not_found() {
        let pool = setup().await;
        assert!(get_event(&pool, "nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn run_sweep_removes_expired() {
        let pool = setup().await;
        let now = chrono::Utc::now().timestamp();
        let old = now - 100 * 86400;
        insert_test_event(&pool, "old", 1, old).await;
        sqlx::query(sql!(
            "UPDATE events SET received_at = ?1 WHERE event_id = 'old'"
        ))
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
        insert_test_event(&pool, "new", 1, now).await;

        let deleted = run_sweep(&pool, &Resolved::uniform(90)).await.unwrap();
        assert_eq!(deleted, 1);

        assert!(get_event(&pool, "old").await.unwrap().is_none());
        assert!(get_event(&pool, "new").await.unwrap().is_some());
    }

    async fn insert_event_with_fingerprint(
        pool: &DbPool,
        event_id: &str,
        project_id: i64,
        fingerprint: &str,
        received_at: i64,
    ) {
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, level, title, received_at, fingerprint)
             VALUES (?1, 'event', ?2, 'testkey', ?3, 'error', 'test title', ?3, ?4)",
        ))
        .bind(event_id)
        .bind(project_id)
        .bind(received_at)
        .bind(fingerprint)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_issue(
        pool: &DbPool,
        fingerprint: &str,
        project_id: i64,
        event_count: i64,
        first_seen: i64,
        last_seen: i64,
    ) {
        sqlx::query(sql!(
            "INSERT INTO issues (fingerprint, project_id, title, level, first_seen, last_seen, event_count, status)
             VALUES (?1, ?2, 'test issue', 'error', ?3, ?4, ?5, 'unresolved')",
        ))
        .bind(fingerprint)
        .bind(project_id)
        .bind(first_seen)
        .bind(last_seen)
        .bind(event_count)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn retention_reconciles_issue_counts() {
        let pool = setup().await;
        let now = chrono::Utc::now().timestamp();
        let old = now - 100 * 86400;

        insert_event_with_fingerprint(&pool, "e1", 1, "fp-a", old).await;
        insert_event_with_fingerprint(&pool, "e2", 1, "fp-a", old).await;
        insert_event_with_fingerprint(&pool, "e3", 1, "fp-a", now).await;
        insert_issue(&pool, "fp-a", 1, 3, old, now).await;

        let deleted = run_sweep(&pool, &Resolved::uniform(90)).await.unwrap();
        assert_eq!(deleted, 2);

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'fp-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);
    }

    #[tokio::test]
    async fn retention_removes_orphaned_issues() {
        let pool = setup().await;
        let now = chrono::Utc::now().timestamp();
        let old = now - 100 * 86400;

        insert_event_with_fingerprint(&pool, "e1", 1, "fp-orphan", old).await;
        insert_issue(&pool, "fp-orphan", 1, 1, old, old).await;

        let deleted = run_sweep(&pool, &Resolved::uniform(90)).await.unwrap();
        assert_eq!(deleted, 1);

        assert!(get_event(&pool, "e1").await.unwrap().is_none());
        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'fp-orphan'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0);
    }

    #[tokio::test]
    async fn retention_leaves_healthy_issues_alone() {
        let pool = setup().await;
        let now = chrono::Utc::now().timestamp();
        let old = now - 100 * 86400;

        insert_event_with_fingerprint(&pool, "a1", 1, "fp-old", old).await;
        insert_event_with_fingerprint(&pool, "a2", 1, "fp-old", old).await;
        insert_issue(&pool, "fp-old", 1, 2, old, old).await;

        insert_event_with_fingerprint(&pool, "b1", 1, "fp-fresh", now).await;
        insert_event_with_fingerprint(&pool, "b2", 1, "fp-fresh", now).await;
        insert_issue(&pool, "fp-fresh", 1, 2, now, now).await;

        let deleted = run_sweep(&pool, &Resolved::uniform(90)).await.unwrap();
        assert_eq!(deleted, 2);

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'fp-old'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0);

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'fp-fresh'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 2);
    }
}
