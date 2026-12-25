use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use dashmap::DashMap;
use sqlx::Row;

use crate::db::sql;

use crate::domain::ProjectStatus;

use super::period::period_to_timestamp;
use super::retention::{pause, CHUNK_LIMIT, ROW_ID};
use super::types::{BoundedCount, ProjectKey, ProjectNavCounts, ProjectRepo, ProjectSummary};

/// Per-project nav badge counts cached with a short TTL, shared via `AppState` (not a global) so each app instance and each test keeps its own map.
pub type NavCountsCache = Arc<DashMap<u64, (ProjectNavCounts, Instant)>>;

/// Nav badges are a display convenience, so 30s trades slight staleness for far fewer full-table aggregations on busy projects.
const NAV_COUNTS_TTL: Duration = Duration::from_secs(30);

/// Ids above this are never auto-provisioned.
pub const MAX_AUTO_PROVISION_ID: u64 = (i64::MAX / 2) as u64;

#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
const CREATE_PROJECT_LOCK_KEY: i64 = -1;

/// Which orgs a project listing covers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OrgScope {
    /// Every org, for superuser and CLI contexts.
    All,
    /// Exactly these orgs. Always canonically sorted and deduped, so two callers with
    /// the same entitlements share one cache entry and cannot see each other's data.
    Orgs(Vec<i64>),
}

impl OrgScope {
    /// Canonicalizing constructor. Sorting and deduping here is what makes the cache
    /// key sound: the key is the literal id list, never a hash, so a collision cannot
    /// serve one caller another's projects.
    pub fn orgs(ids: Vec<i64>) -> Self {
        OrgScope::Orgs(super::canonical_org_ids(ids))
    }

    fn single(org_id: i64) -> Self {
        OrgScope::Orgs(vec![org_id])
    }
}

/// The orgs a browser caller may list projects from. Superusers (admin token and
/// loopback) see everything; everyone else sees the orgs they belong to.
///
/// The system org is excluded: it collects auto-provisioned, unassigned projects and
/// `can_switch_to` already makes it unreachable as an active org, so a stray
/// `organization_members` row for it must not surface those projects here.
pub fn scope_for(active: &crate::orgs::extractor::ActiveOrg) -> OrgScope {
    if active.role.is_none() {
        return OrgScope::All;
    }
    OrgScope::orgs(
        active
            .memberships
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| *id != crate::orgs::SYSTEM_ORG_ID)
            .collect(),
    )
}

/// Assembled project-list result cached with the same short TTL as [`NavCountsCache`], shared via `AppState`. Keyed by the params that shape the SQL result (org scope, sort, period); the name/id `query` filter and the org filter/sort both run over the cached clone, so they stay out of the key.
pub type ProjectListCache =
    Arc<DashMap<(OrgScope, Option<String>, Option<String>), (Vec<ProjectSummary>, Instant)>>;

/// Same rationale as [`NAV_COUNTS_TTL`]: the project list runs full-table GROUP BYs over `events`, so a short staleness window avoids re-aggregating on every render.
const PROJECT_LIST_TTL: Duration = Duration::from_secs(30);

/// Safety valve for [`ProjectListCache`]: over this many entries an insert first drops expired ones. The live key space is tiny in practice (orgs × sort × period).
const PROJECT_LIST_CACHE_MAX_ENTRIES: usize = 512;

/// True while a cache entry of the given age is still within the TTL window.
fn nav_cache_fresh(entry_age: Duration, ttl: Duration) -> bool {
    entry_age < ttl
}

/// Cached wrapper over [`get_nav_counts`]: returns a fresh clone on hit, otherwise recomputes, stores `(counts, now)`, and returns it.
pub async fn nav_counts_cached(
    pool: &crate::db::DbPool,
    cache: &NavCountsCache,
    project_id: u64,
) -> ProjectNavCounts {
    if let Some(entry) = cache.get(&project_id) {
        if nav_cache_fresh(entry.1.elapsed(), NAV_COUNTS_TTL) {
            return entry.0.clone();
        }
    }
    let counts = get_nav_counts(pool, project_id).await;
    cache.insert(project_id, (counts.clone(), Instant::now()));
    counts
}

// --- Read queries ---

/// List projects visible in the given org, with event/issue counts.
/// Optionally narrow by name/id search and a `since` timestamp.
pub async fn list_projects(
    pool: &crate::db::DbPool,
    org_id: i64,
    sort: Option<&str>,
    query: Option<&str>,
    since: Option<i64>,
) -> Result<Vec<ProjectSummary>> {
    list_projects_inner(pool, &OrgScope::single(org_id), sort, query, since).await
}

/// List projects across every org the caller belongs to.
pub async fn list_projects_for_orgs(
    pool: &crate::db::DbPool,
    org_ids: Vec<i64>,
    sort: Option<&str>,
    query: Option<&str>,
    since: Option<i64>,
) -> Result<Vec<ProjectSummary>> {
    list_projects_inner(pool, &OrgScope::orgs(org_ids), sort, query, since).await
}

/// Cached [`list_projects`]: a fresh hit returns the stored list (query-filtered),
/// otherwise recompute the full list, cache it, and return the filtered view. The
/// all-time `first_seen` semantics are unchanged; only the assembled Vec is cached.
/// `period` is one of [`super::period::PERIODS`]; anything else lists all time.
pub async fn list_projects_cached(
    pool: &crate::db::DbPool,
    cache: &ProjectListCache,
    scope: OrgScope,
    sort: Option<&str>,
    query: Option<&str>,
    period: Option<&str>,
) -> Result<Vec<ProjectSummary>> {
    let period = period.filter(|p| period_to_timestamp(p).is_some());
    // Key on the normalized sort, not the raw parameter: the SQL folds every unknown
    // value to the default ORDER BY, so keying on the raw string would let `?sort=aaa`,
    // `?sort=aab`, ... miss the cache forever and re-run the full aggregation per request.
    let key = (
        scope.clone(),
        normalized_sort(sort).map(str::to_string),
        period.map(str::to_string),
    );
    if let Some(entry) = cache.get(&key) {
        if nav_cache_fresh(entry.1.elapsed(), PROJECT_LIST_TTL) {
            let mut projects = entry.0.clone();
            filter_projects_by_query(&mut projects, query);
            return Ok(projects);
        }
    }
    let since = period.and_then(period_to_timestamp);
    let full = list_projects_inner(pool, &scope, sort, None, since).await?;
    // Keying on the membership set instead of a single org makes the live key space
    // per-entitlement rather than per-org, so expiry alone no longer bounds it: drop
    // expired entries first, then evict oldest-first if that was not enough.
    if cache.len() > PROJECT_LIST_CACHE_MAX_ENTRIES {
        cache.retain(|_, (_, inserted)| nav_cache_fresh(inserted.elapsed(), PROJECT_LIST_TTL));
        evict_to_cap(cache, PROJECT_LIST_CACHE_MAX_ENTRIES);
    }
    cache.insert(key, (full.clone(), Instant::now()));
    let mut projects = full;
    filter_projects_by_query(&mut projects, query);
    Ok(projects)
}

/// The sort values that actually change the SQL ordering. Anything else (including
/// `org`, which is sorted in the handler) collapses to the default order.
fn normalized_sort(sort: Option<&str>) -> Option<&str> {
    sort.filter(|s| matches!(*s, "issues" | "events" | "first_seen" | "project_id"))
}

/// Drop oldest entries until the cache is back under `cap`.
fn evict_to_cap(cache: &ProjectListCache, cap: usize) {
    if cache.len() <= cap {
        return;
    }
    let mut entries: Vec<_> = cache
        .iter()
        .map(|e| (e.key().clone(), e.value().1))
        .collect();
    entries.sort_by_key(|(_, inserted)| *inserted);
    for (key, _) in entries.into_iter().take(cache.len().saturating_sub(cap)) {
        cache.remove(&key);
    }
}

/// List all projects across every org (CLI / superuser context).
pub async fn list_all_projects(
    pool: &crate::db::DbPool,
    sort: Option<&str>,
    query: Option<&str>,
    since: Option<i64>,
) -> Result<Vec<ProjectSummary>> {
    list_projects_inner(pool, &OrgScope::All, sort, query, since).await
}

// Repeated in ORDER BY: postgres can't reference a SELECT alias inside an expression.
const FIRST_SEEN: &str = "(SELECT MIN(timestamp) FROM events WHERE project_id = p.project_id)";

async fn list_projects_inner(
    pool: &crate::db::DbPool,
    scope: &OrgScope,
    sort: Option<&str>,
    query: Option<&str>,
    since: Option<i64>,
) -> Result<Vec<ProjectSummary>> {
    // An empty scope entitles the caller to nothing. `IN ()` is not valid SQL on
    // either backend, so this must short-circuit rather than fall through.
    let org_ids: &[i64] = match scope {
        OrgScope::All => &[],
        OrgScope::Orgs(ids) if ids.is_empty() => return Ok(Vec::new()),
        OrgScope::Orgs(ids) => ids,
    };

    let rows = build_list_query(org_ids, sort, since)
        .build()
        .fetch_all(pool)
        .await?;

    let mut projects: Vec<ProjectSummary> = rows.iter().map(map_project_row).collect();
    filter_projects_by_query(&mut projects, query);
    Ok(projects)
}

/// An empty `org_ids` means every org; callers short-circuit an empty scope first.
fn build_list_query(
    org_ids: &[i64],
    sort: Option<&str>,
    since: Option<i64>,
) -> sqlx::QueryBuilder<crate::db::Db> {
    // Safety: order_expr is always a hardcoded literal from this match, never user input.
    // COALESCE over the outer-joined aggregates keeps projects with no events in the
    // period ordering the same way on SQLite and PostgreSQL, which disagree on where
    // NULLs land in a DESC sort.
    let first_seen_order = format!("COALESCE({FIRST_SEEN}, 0)");
    let order_expr = match sort {
        Some("issues") => "COALESCE(i.issue_count, 0)",
        Some("events") => "COALESCE(e.event_count, 0)",
        Some("first_seen") => first_seen_order.as_str(),
        Some("project_id") => "p.project_id",
        _ => "COALESCE(e.last_seen, 0)",
    };

    // Driven from `projects`, not from the event aggregate: a project that received
    // nothing in the period (newly created, dormant) still gets a row, with NULL
    // counts the mapper folds to zero.
    let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(format!(
        "SELECT
            p.project_id,
            p.name,
            p.status,
            p.org_id,
            o.name AS org_name,
            o.slug AS org_slug,
            COALESCE(e.event_count, 0) AS event_count,
            COALESCE(i.issue_count, 0) AS issue_count,
            {FIRST_SEEN} AS first_seen,
            e.last_seen,
            p.platform AS platforms,
            lr.version AS latest_release,
            COALESCE(e.error_count, 0) AS error_count,
            COALESCE(e.transaction_count, 0) AS transaction_count,
            COALESCE(e.session_count, 0) AS session_count,
            COALESCE(e.other_count, 0) AS other_count
         FROM projects p
         JOIN organizations o ON o.org_id = p.org_id
         LEFT JOIN (
            SELECT
                project_id,
                COUNT(*) AS event_count,
                SUM(CASE WHEN item_type = 'event' THEN 1 ELSE 0 END) AS error_count,
                SUM(CASE WHEN item_type = 'transaction' THEN 1 ELSE 0 END) AS transaction_count,
                SUM(CASE WHEN item_type IN ('session', 'sessions') THEN 1 ELSE 0 END) AS session_count,
                SUM(CASE WHEN item_type NOT IN ('event', 'transaction', 'session', 'sessions') THEN 1 ELSE 0 END) AS other_count,
                MAX(timestamp) AS last_seen
            FROM events"
    ));
    if let Some(ts) = since {
        qb.push(" WHERE timestamp >= ");
        qb.push_bind(ts);
    }
    qb.push(
        " GROUP BY project_id
         ) e ON e.project_id = p.project_id
         LEFT JOIN (
            SELECT project_id, COUNT(*) AS issue_count
            FROM issues",
    );
    if let Some(ts) = since {
        qb.push(" WHERE last_seen >= ");
        qb.push_bind(ts);
    }
    qb.push(
        " GROUP BY project_id
         ) i ON i.project_id = p.project_id
         LEFT JOIN (
            SELECT project_id, version FROM (
                SELECT project_id, version,
                       ROW_NUMBER() OVER (
                           PARTITION BY project_id
                           ORDER BY COALESCE(last_event, date_released, created_at) DESC, id DESC
                       ) AS rn
                FROM releases
            ) ranked WHERE rn = 1
         ) lr ON lr.project_id = p.project_id",
    );
    if !org_ids.is_empty() {
        qb.push(" WHERE p.org_id IN (");
        {
            let mut sep = qb.separated(", ");
            for id in org_ids {
                sep.push_bind(*id);
            }
        }
        qb.push(")");
    }
    qb.push(format!(
        " ORDER BY CASE WHEN {FIRST_SEEN} IS NULL THEN 1 ELSE 0 END, {order_expr} DESC, p.project_id DESC"
    ));
    qb
}

/// Narrow the list to projects whose id or name contains `query` (case-insensitive).
/// Client-side so it can run over a cached list without re-querying.
pub fn filter_projects_by_query(projects: &mut Vec<ProjectSummary>, query: Option<&str>) {
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        return;
    };
    let q_lower = q.to_lowercase();
    projects.retain(|p| {
        p.project_id.to_string().contains(&q_lower)
            || p.name
                .as_ref()
                .map(|n| n.to_lowercase().contains(&q_lower))
                .unwrap_or(false)
    });
}

fn map_project_row(row: &crate::db::DbRow) -> ProjectSummary {
    let platforms: Option<String> = row.get("platforms");
    let status: Option<String> = row.get("status");
    // organizations.name is nullable; the slug is NOT NULL, so it is the fallback label.
    let org_name: Option<String> = row.get("org_name");
    ProjectSummary {
        project_id: row.get::<i64, _>("project_id") as u64,
        name: row.get("name"),
        org_id: row.get("org_id"),
        org_name: org_name.unwrap_or_else(|| row.get("org_slug")),
        archived: status
            .and_then(|s| s.parse::<ProjectStatus>().ok())
            .is_some_and(|s| s.is_archived()),
        event_count: row.get::<i64, _>("event_count") as u64,
        issue_count: row.get::<i64, _>("issue_count") as u64,
        first_seen: row.get("first_seen"),
        last_seen: row.get("last_seen"),
        platforms: platforms.unwrap_or_default(),
        latest_release: row.get("latest_release"),
        error_count: row.get::<i64, _>("error_count") as u64,
        transaction_count: row.get::<i64, _>("transaction_count") as u64,
        session_count: row.get::<i64, _>("session_count") as u64,
        other_count: row.get::<i64, _>("other_count") as u64,
    }
}

/// Grab project metadata (name, status, source, platform) in a single query.
pub async fn get_project_info(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Option<super::types::ProjectInfo>> {
    let row = sqlx::query(sql!(
        "SELECT name, status, source, platform FROM projects WHERE project_id = ?1"
    ))
    .bind(project_id as i64)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|row| {
        let status_str: Option<String> = row.get("status");
        super::types::ProjectInfo {
            name: row.get("name"),
            // Unknown status strings default rather than panicking the handler.
            status: status_str
                .and_then(|s| s.parse().ok())
                .unwrap_or(ProjectStatus::Active),
            source: row.get("source"),
            platform: row.get("platform"),
        }
    }))
}

/// Set or clear a project's display name.
pub async fn set_project_name(pool: &crate::db::DbPool, project_id: u64, name: &str) -> Result<()> {
    let name_val: Option<&str> = if name.is_empty() { None } else { Some(name) };
    sqlx::query(sql!(
        "INSERT INTO projects (project_id, name) VALUES (?1, ?2)
         ON CONFLICT(project_id) DO UPDATE SET name = excluded.name"
    ))
    .bind(project_id as i64)
    .bind(name_val)
    .execute(pool)
    .await?;
    Ok(())
}

/// All repos linked to a project.
pub async fn get_project_repos(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<ProjectRepo>> {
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
        .map(|row| ProjectRepo {
            id: row.get("id"),
            project_id: row.get::<i64, _>("project_id") as u64,
            repo_url: row.get("repo_url"),
            forge_type: row.get("forge_type"),
            forge_type_override: row.get("forge_type_override"),
            url_template: row.get("url_template"),
            stack_path_prefix: row.get("stack_path_prefix"),
        })
        .collect())
}

/// Every repo across an org in one query, so a page covering all projects doesn't fan out per project.
pub async fn get_org_repos(pool: &crate::db::DbPool, org_id: i64) -> Result<Vec<ProjectRepo>> {
    let rows = sqlx::query(sql!(
        "SELECT r.id, r.project_id, r.repo_url, r.forge_type, r.forge_type_override,
                r.url_template, r.stack_path_prefix
         FROM project_repos r
         JOIN projects p ON p.project_id = r.project_id
         WHERE p.org_id = ?1
         ORDER BY r.project_id, r.id"
    ))
    .bind(org_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|row| ProjectRepo {
            id: row.get("id"),
            project_id: row.get::<i64, _>("project_id") as u64,
            repo_url: row.get("repo_url"),
            forge_type: row.get("forge_type"),
            forge_type_override: row.get("forge_type_override"),
            url_template: row.get("url_template"),
            stack_path_prefix: row.get("stack_path_prefix"),
        })
        .collect())
}

/// Monitor and transaction counts, plus the badges counted up to `?2` rows.
const NAV_OTHER_COUNTS_SQL: &str = "SELECT
    (SELECT COUNT(*) FROM events WHERE project_id = ?1 AND monitor_slug IS NOT NULL),
    (SELECT COUNT(DISTINCT transaction_name) FROM transaction_metrics WHERE project_id = ?1),
    (SELECT COUNT(*) FROM (SELECT 1 FROM spans WHERE project_id = ?1 LIMIT ?2) s),
    (SELECT COUNT(*) FROM (SELECT 1 FROM logs WHERE project_id = ?1 LIMIT ?2) l),
    (SELECT COUNT(*) FROM (SELECT 1 FROM metrics WHERE project_id = ?1 LIMIT ?2) m),
    (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE project_id = ?1 AND item_type = 'session' LIMIT ?2) x),
    (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE project_id = ?1 AND item_type = 'user_report' LIMIT ?2) x),
    (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE project_id = ?1 AND item_type = 'client_report' LIMIT ?2) x),
    (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE project_id = ?1 AND item_type IN ('profile', 'profile_chunk') LIMIT ?2) x),
    (SELECT COUNT(*) FROM (SELECT 1 FROM events WHERE project_id = ?1 AND item_type = 'replay_event' LIMIT ?2) x)";

/// Load nav badge counts for a project. Every count is index-only; all but
/// monitors and transactions stop at [`BoundedCount::CAP`]. A failed read
/// leaves the counts at zero so the page still renders.
pub async fn get_nav_counts(pool: &crate::db::DbPool, project_id: u64) -> ProjectNavCounts {
    let mut counts = ProjectNavCounts {
        label: project_label(pool, project_id).await,
        ..Default::default()
    };

    match sqlx::query(crate::db::dyn_sql(NAV_OTHER_COUNTS_SQL))
        .bind(project_id as i64)
        .bind((BoundedCount::CAP + 1) as i64)
        .fetch_one(pool)
        .await
    {
        Ok(row) => {
            counts.monitor_count = row.get::<i64, _>(0) as u64;
            counts.transaction_count = row.get::<i64, _>(1) as u64;
            counts.span_count = BoundedCount::from_limited(row.get(2));
            counts.log_count = BoundedCount::from_limited(row.get(3));
            counts.metric_count = BoundedCount::from_limited(row.get(4));
            // Individual session updates; `sessions` aggregate items are not counted.
            counts.session_count = BoundedCount::from_limited(row.get(5));
            counts.user_report_count = BoundedCount::from_limited(row.get(6));
            counts.client_report_count = BoundedCount::from_limited(row.get(7));
            counts.profile_count = BoundedCount::from_limited(row.get(8));
            counts.replay_count = BoundedCount::from_limited(row.get(9));
        }
        Err(e) => tracing::warn!("nav counts for project {project_id}: {e}"),
    }

    counts
}

/// Resolve the display label for a project: stored `name` if set, else
/// `Project {id}`. Never errors; falls back to the id-based label on any
/// DB failure so the heading still renders.
pub async fn project_label(pool: &crate::db::DbPool, project_id: u64) -> String {
    let stored = sqlx::query(sql!("SELECT name FROM projects WHERE project_id = ?1"))
        .bind(project_id as i64)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|row| row.get::<Option<String>, _>(0))
        .filter(|n| !n.trim().is_empty());
    stored.unwrap_or_else(|| format!("Project {}", project_id))
}

/// A project's display label together with the org that owns it, for the
/// cross-project trace legend.
#[derive(Debug, Clone)]
pub struct ProjectLabel {
    pub label: String,
    pub org_id: i64,
    pub org_name: String,
}

/// Labels for a set of projects in one read. Ids that no longer resolve are
/// absent from the map; callers fall back to `Project {id}` the way
/// `project_label` does.
///
/// Scope-blind on purpose: it answers for any id it is given, so a project name
/// and its org's name are an existence oracle. Callers must pass only ids that
/// came back from a scoped read, never ids taken from the request.
pub async fn labels_for(
    pool: &crate::db::DbPool,
    project_ids: &[i64],
) -> Result<std::collections::HashMap<i64, ProjectLabel>> {
    if project_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut qb = sqlx::QueryBuilder::<crate::db::Db>::new(
        "SELECT p.project_id, p.name, p.org_id, o.name AS org_name
         FROM projects p LEFT JOIN organizations o ON o.org_id = p.org_id
         WHERE p.project_id IN (",
    );
    let mut sep = qb.separated(", ");
    for id in project_ids {
        sep.push_bind(*id);
    }
    qb.push(")");

    let rows = qb.build().fetch_all(pool).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let project_id: i64 = row.get("project_id");
            let name: Option<String> = row.get("name");
            let org_name: Option<String> = row.get("org_name");
            let org_id: i64 = row.get("org_id");
            (
                project_id,
                ProjectLabel {
                    label: name
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| format!("Project {project_id}")),
                    org_id,
                    org_name: org_name
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| format!("Org {org_id}")),
                },
            )
        })
        .collect())
}

pub async fn count_distinct_projects(pool: &crate::db::DbPool) -> Result<usize> {
    let row = sqlx::query(sql!("SELECT COUNT(DISTINCT project_id) FROM project_keys"))
        .fetch_one(pool)
        .await?;
    Ok(row.get::<i64, _>(0) as usize)
}

/// Look up a project key by its public key string.
pub async fn get_project_key(
    pool: &crate::db::DbPool,
    public_key: &str,
) -> Result<Option<ProjectKey>> {
    let row = sqlx::query(sql!(
        "SELECT public_key, project_id, status, label, created_at
         FROM project_keys WHERE public_key = ?1"
    ))
    .bind(public_key)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|row| {
        let status_str: String = row.get("status");
        ProjectKey {
            public_key: row.get("public_key"),
            project_id: row.get::<i64, _>("project_id") as u64,
            status: status_str.parse().unwrap_or_default(),
            label: row.get("label"),
            created_at: row.get("created_at"),
        }
    }))
}

/// All keys for a project, ordered by creation time.
pub async fn list_project_keys(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Vec<ProjectKey>> {
    let rows = sqlx::query(sql!(
        "SELECT public_key, project_id, status, label, created_at
         FROM project_keys WHERE project_id = ?1 ORDER BY created_at"
    ))
    .bind(project_id as i64)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let status_str: String = row.get("status");
            ProjectKey {
                public_key: row.get("public_key"),
                project_id: row.get::<i64, _>("project_id") as u64,
                status: status_str.parse().unwrap_or_default(),
                label: row.get("label"),
                created_at: row.get("created_at"),
            }
        })
        .collect())
}

/// Check whether a project is active or archived.
pub async fn get_project_status(
    pool: &crate::db::DbPool,
    project_id: u64,
) -> Result<Option<ProjectStatus>> {
    let row = sqlx::query(sql!("SELECT status FROM projects WHERE project_id = ?1"))
        .bind(project_id as i64)
        .fetch_optional(pool)
        .await?;

    Ok(row.map(|row| {
        let s: String = row.get("status");
        // Match `list_projects` / `get_project_key`: an unrecognised value
        // (manual DB edit, mid-rollout migration) defaults rather than panics.
        s.parse().unwrap_or_default()
    }))
}

// --- Write operations ---

/// Create a new project with its first key. Returns (project_id, public_key).
pub async fn create_project(
    pool: &crate::db::DbPool,
    org_id: i64,
    name: &str,
    platform: Option<&str>,
) -> Result<(u64, String)> {
    super::check_len("name", name)?;
    super::check_len("platform", platform.unwrap_or_default())?;
    let mut tx = crate::db::begin_write(pool).await?;

    // Serialises id allocation; the key sits outside the org-id range the member guards lock on.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    sqlx::query(sql!("SELECT pg_advisory_xact_lock(?1)"))
        .bind(CREATE_PROJECT_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query(sql!(
        "SELECT MAX(id) FROM (
            SELECT MAX(project_id) AS id FROM projects WHERE project_id <= ?1
            UNION ALL
            SELECT MAX(project_id) AS id FROM events WHERE project_id <= ?1
         ) AS t"
    ))
    // Above MAX_AUTO_PROVISION_ID, so a project claimed at that id can't make every create collide.
    .bind(i64::MAX / 4 * 3)
    .fetch_one(&mut *tx)
    .await?;
    let max: Option<i64> = row.get(0);
    let project_id = max
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("project id space exhausted"))?;

    let public_key = crate::util::crypto::random_hex::<16>();
    let name_val: Option<&str> = if name.is_empty() { None } else { Some(name) };
    sqlx::query(sql!(
        "INSERT INTO projects (project_id, name, status, source, org_id, platform)
         VALUES (?1, ?2, 'active', 'manual', ?3, ?4)"
    ))
    .bind(project_id)
    .bind(name_val)
    .bind(org_id)
    .bind(platform)
    .execute(&mut *tx)
    .await?;
    sqlx::query(sql!(
        "INSERT INTO project_keys (public_key, project_id, status, label) VALUES (?1, ?2, 'active', ?3)"
    ))
    .bind(&public_key)
    .bind(project_id)
    .bind(None::<&str>)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok((u64::try_from(project_id)?, public_key))
}

/// Archive a project. Returns 0 if it doesn't exist.
pub async fn archive_project(pool: &crate::db::DbPool, project_id: u64) -> Result<u64> {
    let result = sqlx::query(sql!(
        "UPDATE projects SET status = 'archived' WHERE project_id = ?1"
    ))
    .bind(project_id as i64)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Bring a project back from archived. Returns 0 if it doesn't exist.
pub async fn unarchive_project(pool: &crate::db::DbPool, project_id: u64) -> Result<u64> {
    let result = sqlx::query(sql!(
        "UPDATE projects SET status = 'active' WHERE project_id = ?1"
    ))
    .bind(project_id as i64)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Outcome of an open-mode project claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectClaim {
    /// This call created the project and registered the key.
    Claimed,
    /// The claim was lost: the project already existed or the key is already registered; nothing was written.
    AlreadyExisted,
}

/// Claims a new project for a key; the project insert arbitrates concurrent first-contact keys.
pub async fn ensure_project_key(
    pool: &crate::db::DbPool,
    project_id: u64,
    public_key: &str,
) -> Result<ProjectClaim> {
    let mut tx = pool.begin().await?;
    let project_inserted = sqlx::query(sql!(
        "INSERT INTO projects (project_id, status, source) VALUES (?1, 'active', 'auto') ON CONFLICT (project_id) DO NOTHING"
    ))
    .bind(project_id as i64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if project_inserted == 0 {
        tx.rollback().await?;
        return Ok(ProjectClaim::AlreadyExisted);
    }
    let key_inserted = sqlx::query(sql!(
        "INSERT INTO project_keys (public_key, project_id, status) VALUES (?1, ?2, 'active') ON CONFLICT (public_key) DO NOTHING"
    ))
    .bind(public_key)
    .bind(project_id as i64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if key_inserted == 0 {
        tx.rollback().await?;
        return Ok(ProjectClaim::AlreadyExisted);
    }
    tx.commit().await?;
    Ok(ProjectClaim::Claimed)
}

/// Generate a new key for a project. Returns the public_key hex string.
pub async fn create_project_key(
    pool: &crate::db::DbPool,
    project_id: u64,
    label: Option<&str>,
) -> Result<String> {
    let public_key = crate::util::crypto::random_hex::<16>();
    sqlx::query(sql!(
        "INSERT INTO project_keys (public_key, project_id, status, label) VALUES (?1, ?2, 'active', ?3)"
    ))
    .bind(&public_key)
    .bind(project_id as i64)
    .bind(label)
    .execute(pool)
    .await?;
    Ok(public_key)
}

/// Delete a project key scoped to the given project. Returns 0 if not found.
pub async fn delete_project_key(
    pool: &crate::db::DbPool,
    project_id: u64,
    public_key: &str,
) -> Result<u64> {
    let result = sqlx::query(sql!(
        "DELETE FROM project_keys WHERE public_key = ?1 AND project_id = ?2"
    ))
    .bind(public_key)
    .bind(project_id as i64)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Link a repo to a project (or update its settings if already linked).
pub async fn upsert_project_repo(
    pool: &crate::db::DbPool,
    project_id: u64,
    repo_url: &str,
    forge_type: &str,
    forge_type_override: Option<&str>,
    url_template: Option<&str>,
    stack_path_prefix: Option<&str>,
) -> Result<()> {
    sqlx::query(sql!(
        "INSERT INTO project_repos
             (project_id, repo_url, forge_type, forge_type_override, url_template,
              stack_path_prefix)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(project_id, repo_url) DO UPDATE SET
             forge_type = excluded.forge_type,
             forge_type_override = excluded.forge_type_override,
             url_template = excluded.url_template,
             stack_path_prefix = excluded.stack_path_prefix"
    ))
    .bind(project_id as i64)
    .bind(repo_url)
    .bind(forge_type)
    .bind(forge_type_override)
    .bind(url_template)
    .bind(stack_path_prefix)
    .execute(pool)
    .await?;
    Ok(())
}

/// Unlink a repo from a project. Returns 0 if it wasn't found.
pub async fn delete_project_repo(
    pool: &crate::db::DbPool,
    project_id: u64,
    repo_id: i64,
) -> Result<u64> {
    let result = sqlx::query(sql!(
        "DELETE FROM project_repos WHERE id = ?1 AND project_id = ?2"
    ))
    .bind(repo_id)
    .bind(project_id as i64)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub struct UnassignedProject {
    pub project_id: i64,
    pub name: Option<String>,
    pub source: Option<String>,
}

/// Projects still in org_id=1 (system/unassigned); shown in the superuser triage view.
pub async fn list_unassigned_projects(pool: &crate::db::DbPool) -> Result<Vec<UnassignedProject>> {
    let rows = sqlx::query(sql!(
        "SELECT project_id, name, source FROM projects WHERE org_id = ?1 ORDER BY project_id"
    ))
    .bind(crate::orgs::SYSTEM_ORG_ID)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| UnassignedProject {
            project_id: r.get("project_id"),
            name: r.get("name"),
            source: r.get("source"),
        })
        .collect())
}

/// Move a project into `to_org_id`, but only if it is currently in `from_org_id`.
/// Carries the org-denormalized alert/digest rows along and unlinks notification
/// integrations. Returns `Ok(false)` when the project wasn't in `from_org_id`
/// (a concurrent move/delete raced us), leaving all rows untouched.
pub async fn move_project_to_org(
    writer_pool: &crate::db::DbPool,
    project_id: i64,
    from_org_id: i64,
    to_org_id: i64,
) -> Result<bool> {
    let mut tx = writer_pool.begin().await?;

    let moved = sqlx::query(sql!(
        "UPDATE projects SET org_id = ?1 WHERE project_id = ?2 AND org_id = ?3"
    ))
    .bind(to_org_id)
    .bind(project_id)
    .bind(from_org_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if moved == 0 {
        tx.rollback().await?;
        return Ok(false);
    }

    sqlx::query(sql!(
        "UPDATE alert_rules SET org_id = ?1 WHERE project_id = ?2"
    ))
    .bind(to_org_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(sql!(
        "UPDATE digest_schedules SET org_id = ?1 WHERE project_id = ?2"
    ))
    .bind(to_org_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    // Notification integrations belong to the source org; dropping the links
    // stops deliveries to it after the move (the new org re-adds its own).
    sqlx::query(sql!(
        "DELETE FROM project_integrations WHERE project_id = ?1"
    ))
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    // Same for queued deliveries and exclusions: they name an integration the project can no longer reach.
    sqlx::query(sql!(
        "DELETE FROM notification_delivery_queue WHERE project_id = ?1"
    ))
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(sql!(
        "DELETE FROM integration_exclusions WHERE project_id = ?1"
    ))
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(true)
}

/// Upsert an org by slug. Returns its org_id.
pub async fn upsert_organization(
    pool: &crate::db::DbPool,
    slug: &str,
    name: Option<&str>,
) -> Result<u64> {
    sqlx::query(sql!(
        "INSERT INTO organizations (slug, name) VALUES (?1, ?2)
         ON CONFLICT(slug) DO UPDATE SET name = COALESCE(excluded.name, organizations.name)"
    ))
    .bind(slug)
    .bind(name)
    .execute(pool)
    .await?;
    let row = sqlx::query(sql!("SELECT org_id FROM organizations WHERE slug = ?1"))
        .bind(slug)
        .fetch_one(pool)
        .await?;
    Ok(row.get::<i64, _>("org_id") as u64)
}

/// Upsert a project that came in via Sentry API sync. An existing project moves
/// to `org_id` only from the system org.
pub async fn upsert_synced_project(
    pool: &crate::db::DbPool,
    project_id: u64,
    name: &str,
    org_id: u64,
) -> Result<()> {
    sqlx::query(sql!(
        "INSERT INTO projects (project_id, name, status, source, org_id) VALUES (?1, ?2, 'active', 'synced', ?3)
         ON CONFLICT(project_id) DO UPDATE SET name = excluded.name, source = 'synced'"
    ))
    .bind(project_id as i64)
    .bind(name)
    .bind(org_id as i64)
    .execute(pool)
    .await?;

    // Moving a project within the system org would only unlink its integrations.
    if org_id as i64 != crate::orgs::SYSTEM_ORG_ID {
        move_project_to_org(
            pool,
            project_id as i64,
            crate::orgs::SYSTEM_ORG_ID,
            org_id as i64,
        )
        .await?;
    }
    Ok(())
}

/// Upsert a project key imported from a Sentry sync.
/// Inserts an active key if it doesn't exist yet, otherwise leaves it alone.
/// An inactive key is not imported, and a row left by an earlier sync is deleted.
pub async fn upsert_synced_key(
    pool: &crate::db::DbPool,
    project_id: u64,
    public_key: &str,
    label: Option<&str>,
    active: bool,
) -> Result<()> {
    if !active {
        sqlx::query(sql!(
            "DELETE FROM project_keys WHERE public_key = ?1 AND project_id = ?2"
        ))
        .bind(public_key)
        .bind(project_id as i64)
        .execute(pool)
        .await?;
        return Ok(());
    }

    sqlx::query(sql!(
        "INSERT INTO project_keys (public_key, project_id, status, label) VALUES (?1, ?2, 'active', ?3)
         ON CONFLICT (public_key) DO NOTHING"
    ))
    .bind(public_key)
    .bind(project_id as i64)
    .bind(label)
    .execute(pool)
    .await?;

    Ok(())
}

/// Project-scoped tables deleted by a plain `WHERE project_id = ?1`. Excludes
/// `projects` itself and the child tables reached via subquery (attachments,
/// alert_state). The guard test below fails if a new `project_id`-bearing
/// table is added without being listed here.
const PROJECT_SCOPED_TABLES: &[&str] = &[
    "events",
    "logs",
    "spans",
    "metrics",
    "issues",
    "issue_tag_values",
    "project_keys",
    "project_repos",
    "releases",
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
    "project_integrations",
    "alert_rules",
    "digest_schedules",
    "api_keys",
    "sourcemaps",
    "upload_chunks",
    "session_aggregates",
    "transaction_metrics",
    "issue_external_links",
    "replay_metadata",
    "integration_exclusions",
    "notification_delivery_queue",
    "project_retention",
    "client_report_outcomes",
];

/// Delete a project and all it owns, reusing the caller's transaction.
pub async fn delete_project_in_tx(
    tx: &mut sqlx::Transaction<'_, crate::db::Db>,
    project_id: i64,
) -> Result<()> {
    let pid = project_id;

    sqlx::query(sql!(
        "DELETE FROM attachments WHERE event_id IN (
            SELECT event_id FROM events WHERE project_id = ?1
        )"
    ))
    .bind(pid)
    .execute(&mut **tx)
    .await?;

    sqlx::query(sql!(
        "DELETE FROM alert_state WHERE alert_rule_id IN (
            SELECT id FROM alert_rules WHERE project_id = ?1
        )"
    ))
    .bind(pid)
    .execute(&mut **tx)
    .await?;

    for table in PROJECT_SCOPED_TABLES {
        let raw = format!("DELETE FROM {table} WHERE project_id = ?1");
        sqlx::query(crate::db::dyn_sql(&raw))
            .bind(pid)
            .execute(&mut **tx)
            .await?;
    }

    sqlx::query(sql!("DELETE FROM projects WHERE project_id = ?1"))
        .bind(pid)
        .execute(&mut **tx)
        .await?;

    Ok(())
}

/// Chunk-delete rows matching `where_clause` (binding ?1 = pid), pausing
/// between chunks so a waiting writer can grab the DB write lock.
async fn chunked_delete(
    pool: &crate::db::DbPool,
    table: &'static str,
    where_clause: &'static str,
    pid: i64,
) -> Result<()> {
    loop {
        let raw = format!(
            "DELETE FROM {table} WHERE {ROW_ID} IN (
                SELECT {ROW_ID} FROM {table} WHERE {where_clause} LIMIT ?2
            )"
        );
        let deleted = sqlx::query(crate::db::dyn_sql(&raw))
            .bind(pid)
            .bind(CHUNK_LIMIT)
            .execute(pool)
            .await?
            .rows_affected();

        if deleted < CHUNK_LIMIT as u64 {
            return Ok(());
        }
        pause().await;
    }
}

/// Chunk-delete a project's high-volume rows (attachments, events, logs,
/// spans, metrics, issue tags) outside any transaction, so a following transactional
/// cascade only holds the write lock for the small metadata tables.
pub(crate) async fn prechunk_project_data(pool: &crate::db::DbPool, pid: i64) -> Result<()> {
    chunked_delete(
        pool,
        "attachments",
        "event_id IN (SELECT event_id FROM events WHERE project_id = ?1)",
        pid,
    )
    .await?;
    for table in ["events", "logs", "spans", "metrics", "issue_tag_values"] {
        chunked_delete(pool, table, "project_id = ?1", pid).await?;
    }
    Ok(())
}

/// Delete a project and everything it owns (events, issues, keys, repos, releases).
pub async fn delete_project(pool: &crate::db::DbPool, project_id: u64) -> Result<()> {
    let pid = project_id as i64;

    prechunk_project_data(pool, pid).await?;

    let mut tx = pool.begin().await?;
    delete_project_in_tx(&mut tx, pid).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::test_helpers::*;

    const ORG_A: i64 = 1;
    const ORG_B: i64 = 2;

    #[tokio::test]
    async fn get_nav_counts_counts_every_badge() {
        use crate::ingest::models::ItemType;

        let pool = open_test_db().await;
        let typed = [
            ItemType::Session,
            ItemType::Session,
            ItemType::Sessions,
            ItemType::UserReport,
            ItemType::ClientReport,
            ItemType::ClientReport,
            ItemType::Profile,
            ItemType::ProfileChunk,
            ItemType::ReplayEvent,
            ItemType::Transaction,
        ];
        for (i, t) in typed.into_iter().enumerate() {
            insert_typed_event(&pool, &format!("t{i}"), 1, t, 100, 100, None).await;
        }
        insert_typed_event(&pool, "other", 2, ItemType::Session, 100, 100, None).await;
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, monitor_slug)
             VALUES ('c1', 'check_in', 1, 'testkey', 100, 100, 'nightly')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        insert_test_transaction_metric(&pool, 1, "/a", 0, 100).await;
        insert_test_transaction_metric(&pool, 1, "/a", 3600, 100).await;
        insert_test_transaction_metric(&pool, 1, "/b", 0, 100).await;
        insert_test_span(&pool, "s1", 1, 100, 100).await;
        insert_test_span(&pool, "s2", 1, 100, 100).await;
        insert_test_log(&pool, 1, 100, 100).await;
        insert_test_metric(&pool, 1, 100, 100).await;
        insert_test_metric(&pool, 1, 100, 100).await;
        insert_test_metric(&pool, 1, 100, 100).await;

        let n = get_nav_counts(&pool, 1).await;
        let exact = |count| BoundedCount {
            count,
            capped: false,
        };
        assert_eq!(n.session_count, exact(2));
        assert_eq!(n.user_report_count, exact(1));
        assert_eq!(n.client_report_count, exact(2));
        assert_eq!(n.profile_count, exact(2));
        assert_eq!(n.replay_count, exact(1));
        assert_eq!(n.monitor_count, 1);
        assert_eq!(n.transaction_count, 2);
        assert_eq!(n.span_count, exact(2));
        assert_eq!(n.log_count, exact(1));
        assert_eq!(n.metric_count, exact(3));
        assert_eq!(n.label, "Project 1");
    }

    /// `n` rows of `project_id` in each of spans, logs and metrics.
    async fn seed_bounded_rows(pool: &crate::db::DbPool, project_id: i64, n: i64) {
        let seq = format!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < {n})"
        );
        sqlx::query(crate::db::dyn_sql(&format!(
            "{seq} INSERT INTO spans (span_id, project_id, public_key, timestamp, received_at)
             SELECT 'p{project_id}-' || x, {project_id}, 'testkey', x, x FROM seq"
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(crate::db::dyn_sql(&format!(
            "{seq} INSERT INTO logs (payload, project_id, public_key, timestamp, received_at)
             SELECT ?1, {project_id}, 'testkey', x, x FROM seq"
        )))
        .bind(&[0u8] as &[u8])
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(crate::db::dyn_sql(&format!(
            "{seq} INSERT INTO metrics (project_id, timestamp, received_at, mri, metric_type)
             SELECT {project_id}, x, x, 'c:test@none', 'c' FROM seq"
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn get_nav_counts_caps_spans_logs_and_metrics() {
        let pool = open_test_db().await;
        let cap = BoundedCount::CAP as i64;
        seed_bounded_rows(&pool, 1, cap + 5).await;
        seed_bounded_rows(&pool, 2, cap).await;

        let over = get_nav_counts(&pool, 1).await;
        let capped = BoundedCount {
            count: BoundedCount::CAP + 1,
            capped: true,
        };
        assert_eq!(over.span_count, capped);
        assert_eq!(over.log_count, capped);
        assert_eq!(over.metric_count, capped);

        let at = get_nav_counts(&pool, 2).await;
        let exact = BoundedCount {
            count: BoundedCount::CAP,
            capped: false,
        };
        assert_eq!(at.span_count, exact);
        assert_eq!(at.log_count, exact);
        assert_eq!(at.metric_count, exact);
    }

    #[tokio::test]
    async fn nav_count_plans_are_index_only() {
        let pool = open_test_db().await;
        sqlx::query(sql!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, monitor_slug)
             SELECT 'e-' || x, CASE x % 3 WHEN 0 THEN 'event' WHEN 1 THEN 'session' ELSE 'check_in' END,
                    1 + x % 4, 'testkey', x, x, CASE x % 3 WHEN 2 THEN 'cron' END
             FROM seq"
        ))
        .execute(&pool)
        .await
        .unwrap();
        for p in 1..=4 {
            seed_bounded_rows(&pool, p, 500).await;
            for h in 0..50 {
                insert_test_transaction_metric(&pool, p, &format!("/t{}", h % 10), h * 3600, 1)
                    .await;
            }
        }

        #[cfg(feature = "sqlite")]
        let plan = {
            seed_sqlite_stat1(&pool, VIRT1_STAT1).await;
            query_plan(&pool, NAV_OTHER_COUNTS_SQL, bind_other_counts).await
        };
        #[cfg(not(feature = "sqlite"))]
        let plan = {
            sqlx::query("VACUUM ANALYZE events, spans, logs, metrics, transaction_metrics")
                .execute(&pool)
                .await
                .unwrap();
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            query_plan(&mut *tx, NAV_OTHER_COUNTS_SQL, bind_other_counts).await
        };

        let tables = ["events", "spans", "logs", "metrics", "transaction_metrics"];
        #[cfg(feature = "sqlite")]
        {
            let reads: Vec<&String> = plan
                .iter()
                .filter(|d| {
                    let mut w = d.split_whitespace();
                    matches!(w.next(), Some("SEARCH" | "SCAN"))
                        && w.next().is_some_and(|t| tables.contains(&t))
                })
                .collect();
            for t in tables {
                assert!(
                    reads.iter().any(|d| d.split_whitespace().nth(1) == Some(t)),
                    "{t} not read: {plan:#?}"
                );
            }
            assert!(
                reads.iter().all(|d| d.contains("COVERING INDEX")),
                "{plan:#?}"
            );
        }
        #[cfg(not(feature = "sqlite"))]
        {
            for t in tables {
                assert!(
                    plan.iter()
                        .any(|d| d.contains("Index Only Scan") && d.contains(&format!(" on {t} "))),
                    "{t} not index-only: {plan:#?}"
                );
            }
            assert!(
                !plan.iter().any(|d| d.contains("Seq Scan")
                    || d.contains("Bitmap Heap Scan")
                    || d.contains("Index Scan using")),
                "{plan:#?}"
            );
        }
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_events_project_type_time")),
            "{plan:#?}"
        );
        assert!(
            plan.iter().any(|d| d.contains("idx_events_monitor")),
            "{plan:#?}"
        );
    }

    fn bind_other_counts(q: PlanQuery) -> PlanQuery {
        q.bind(1i64).bind((BoundedCount::CAP + 1) as i64)
    }

    // The membership-set key makes the live key space per-entitlement rather than
    // per-org, so expiry alone no longer bounds it; the cap has to actually cap.
    #[test]
    fn evict_to_cap_drops_oldest_first() {
        let cache: ProjectListCache = Default::default();
        for i in 0..10i64 {
            cache.insert(
                (OrgScope::orgs(vec![i]), None, None),
                (Vec::new(), Instant::now()),
            );
        }
        assert_eq!(cache.len(), 10);

        evict_to_cap(&cache, 4);
        assert_eq!(cache.len(), 4, "must evict down to the cap");
        // Insertion order is ascending, so the survivors are the newest keys.
        for i in 6..10i64 {
            assert!(
                cache.contains_key(&(OrgScope::orgs(vec![i]), None, None)),
                "newest entries must survive"
            );
        }
    }

    #[tokio::test]
    async fn ensure_project_key_second_key_for_new_project_is_told_it_already_existed() {
        let pool = open_test_db().await;
        assert_eq!(
            ensure_project_key(&pool, 7, "first").await.unwrap(),
            ProjectClaim::Claimed
        );
        assert_eq!(
            ensure_project_key(&pool, 7, "second").await.unwrap(),
            ProjectClaim::AlreadyExisted
        );
        let keys = list_project_keys(&pool, 7).await.unwrap();
        assert_eq!(keys.len(), 1, "the losing key must not be registered");
        assert_eq!(keys[0].public_key, "first");
    }

    #[tokio::test]
    async fn ensure_project_key_known_key_for_new_project_leaves_no_ghost_project() {
        let pool = open_test_db().await;
        assert_eq!(
            ensure_project_key(&pool, 7, "k").await.unwrap(),
            ProjectClaim::Claimed
        );
        assert_eq!(
            ensure_project_key(&pool, 8, "k").await.unwrap(),
            ProjectClaim::AlreadyExisted
        );
        assert!(
            get_project_status(&pool, 8).await.unwrap().is_none(),
            "the losing project row must be rolled back"
        );
        let key = get_project_key(&pool, "k").await.unwrap().expect("key row");
        assert_eq!(key.project_id, 7);
    }

    #[tokio::test]
    async fn ensure_project_key_same_key_twice_keeps_the_row() {
        let pool = open_test_db().await;
        ensure_project_key(&pool, 7, "only").await.unwrap();
        assert_eq!(
            ensure_project_key(&pool, 7, "only").await.unwrap(),
            ProjectClaim::AlreadyExisted
        );
        let key = get_project_key(&pool, "only")
            .await
            .unwrap()
            .expect("key row must survive the second call");
        assert_eq!(key.project_id, 7);
    }

    #[tokio::test]
    async fn project_repo_round_trips_prefix_and_forge_override() {
        let pool = open_test_db().await;

        upsert_project_repo(
            &pool,
            42,
            "https://git.gofranz.com/franz/stackpit",
            "unknown",
            Some("gitea"),
            None,
            Some("services/api/"),
        )
        .await
        .unwrap();

        let repos = get_project_repos(&pool, 42).await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].forge_type, "unknown");
        assert_eq!(repos[0].forge_type_override.as_deref(), Some("gitea"));
        assert_eq!(repos[0].stack_path_prefix.as_deref(), Some("services/api/"));

        // The upsert must overwrite the new columns too, or clearing an override does nothing.
        upsert_project_repo(
            &pool,
            42,
            "https://git.gofranz.com/franz/stackpit",
            "unknown",
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let repos = get_project_repos(&pool, 42).await.unwrap();
        assert_eq!(repos.len(), 1, "upsert must not create a second row");
        assert!(repos[0].forge_type_override.is_none());
        assert!(repos[0].stack_path_prefix.is_none());
    }

    #[test]
    fn effective_forge_type_prefers_the_override() {
        let mut repo = ProjectRepo {
            id: 1,
            project_id: 1,
            repo_url: "https://git.gofranz.com/franz/stackpit".into(),
            forge_type: "unknown".into(),
            forge_type_override: Some("gitea".into()),
            url_template: None,
            stack_path_prefix: None,
        };
        assert_eq!(repo.effective_forge_type(), "gitea");

        repo.forge_type_override = None;
        assert_eq!(repo.effective_forge_type(), "unknown");

        // "Detected automatically" submits an empty string, not NULL.
        repo.forge_type_override = Some(String::new());
        assert_eq!(repo.effective_forge_type(), "unknown");
    }

    /// An inert repository produces no source links and matches no tracker, so
    /// it has to be visibly distinct from a working one.
    #[test]
    fn is_inert_follows_the_effective_type() {
        let mut repo = ProjectRepo {
            id: 1,
            project_id: 1,
            repo_url: "https://git.gofranz.com/franz/stackpit".into(),
            forge_type: "unknown".into(),
            forge_type_override: None,
            url_template: None,
            stack_path_prefix: None,
        };
        assert!(repo.is_inert());

        repo.forge_type_override = Some("gitea".into());
        assert!(!repo.is_inert(), "an override is what fixes it");

        repo.forge_type_override = None;
        repo.forge_type = "github".into();
        assert!(!repo.is_inert());
    }

    /// The inline edit form posts to the same upsert route as "add", so a
    /// changed override has to land on the existing row rather than a new one.
    #[tokio::test]
    async fn editing_a_repo_in_place_updates_the_row_it_was_rendered_from() {
        let pool = open_test_db().await;
        let url = "https://git.gofranz.com/franz/stackpit";
        upsert_project_repo(&pool, 42, url, "unknown", None, None, None)
            .await
            .unwrap();
        let before = get_project_repos(&pool, 42).await.unwrap();
        assert!(before[0].is_inert());
        let id = before[0].id;

        upsert_project_repo(&pool, 42, url, "unknown", Some("gitea"), None, Some("api/"))
            .await
            .unwrap();

        let after = get_project_repos(&pool, 42).await.unwrap();
        assert_eq!(after.len(), 1, "the edit must not orphan the old row");
        assert_eq!(after[0].id, id, "and must keep its id");
        assert!(!after[0].is_inert());
        assert_eq!(after[0].stack_path_prefix.as_deref(), Some("api/"));
    }

    #[test]
    fn evict_to_cap_is_a_noop_under_the_cap() {
        let cache: ProjectListCache = Default::default();
        cache.insert(
            (OrgScope::orgs(vec![1]), None, None),
            (Vec::new(), Instant::now()),
        );
        evict_to_cap(&cache, 4);
        assert_eq!(cache.len(), 1);
    }

    // Unknown sort values all fold to the same SQL ordering, so they must fold to the
    // same cache key too, or an attacker-controlled `?sort=` re-runs the aggregation.
    #[tokio::test]
    async fn unknown_sorts_share_one_cache_entry() {
        let pool = open_test_db().await;
        let cache: ProjectListCache = Default::default();
        set_project_org(&pool, 1, ORG_B).await;
        let scope = OrgScope::orgs(vec![ORG_B]);

        for s in ["aaa", "aab", "org", ""] {
            list_projects_cached(&pool, &cache, scope.clone(), Some(s), None, None)
                .await
                .unwrap();
        }
        assert_eq!(cache.len(), 1, "unknown sorts must not each get a key");

        list_projects_cached(&pool, &cache, scope, Some("issues"), None, None)
            .await
            .unwrap();
        assert_eq!(cache.len(), 2, "a real sort still gets its own key");
    }

    #[tokio::test]
    async fn same_period_hits_the_cache_until_the_ttl() {
        let pool = open_test_db().await;
        let cache: ProjectListCache = Default::default();
        set_project_org(&pool, 1, ORG_A).await;
        let scope = OrgScope::orgs(vec![ORG_A]);
        let now = chrono::Utc::now().timestamp();
        insert_test_event(&pool, "e1", 1, now - 60, None, None, None).await;

        let first = list_projects_cached(&pool, &cache, scope.clone(), None, None, Some("24h"))
            .await
            .unwrap();
        insert_test_event(&pool, "e2", 1, now - 30, None, None, None).await;
        let second = list_projects_cached(&pool, &cache, scope, None, None, Some("24h"))
            .await
            .unwrap();

        assert_eq!(first[0].event_count, 1);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn distinct_periods_get_distinct_entries() {
        let pool = open_test_db().await;
        let cache: ProjectListCache = Default::default();
        set_project_org(&pool, 1, ORG_A).await;
        let scope = OrgScope::orgs(vec![ORG_A]);

        for p in ["1h", "24h", "7d"] {
            list_projects_cached(&pool, &cache, scope.clone(), None, None, Some(p))
                .await
                .unwrap();
        }
        assert_eq!(cache.len(), 3);
    }

    #[tokio::test]
    async fn unknown_and_blank_periods_share_the_all_time_entry() {
        let pool = open_test_db().await;
        let cache: ProjectListCache = Default::default();
        set_project_org(&pool, 1, ORG_A).await;
        let scope = OrgScope::orgs(vec![ORG_A]);

        for p in [None, Some(""), Some("bogus")] {
            list_projects_cached(&pool, &cache, scope.clone(), None, None, p)
                .await
                .unwrap();
        }
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&(scope, None, None)));
    }

    #[test]
    fn scope_for_superuser_is_all_orgs() {
        use crate::orgs::extractor::ActiveOrg;
        assert_eq!(scope_for(&ActiveOrg::bare(1, None)), OrgScope::All);
    }

    // A membership row for the system org must not surface every auto-provisioned,
    // unassigned project; org 1 is superuser-only by construction.
    #[test]
    fn scope_for_drops_the_system_org() {
        use crate::orgs::extractor::ActiveOrg;
        use crate::orgs::{Role, SYSTEM_ORG_ID};

        let active = ActiveOrg::with_memberships(
            9,
            Some(Role::Member),
            vec![(SYSTEM_ORG_ID, Role::Owner), (9, Role::Member)],
        );
        assert_eq!(scope_for(&active), OrgScope::Orgs(vec![9]));
    }

    #[test]
    fn scope_for_canonicalizes_and_fails_closed() {
        use crate::orgs::extractor::ActiveOrg;
        use crate::orgs::Role;

        let active = ActiveOrg::with_memberships(
            5,
            Some(Role::Member),
            vec![(9, Role::Member), (5, Role::Owner), (9, Role::Member)],
        );
        assert_eq!(scope_for(&active), OrgScope::Orgs(vec![5, 9]));

        let orphan = ActiveOrg::with_memberships(5, Some(Role::Member), Vec::new());
        assert_eq!(scope_for(&orphan), OrgScope::Orgs(Vec::new()));
    }

    // Ensure the org row exists, then upsert the project with the given org_id.
    async fn set_project_org(pool: &crate::db::DbPool, project_id: i64, org_id: i64) {
        sqlx::query(sql!(
            "INSERT INTO organizations (org_id, slug, name) VALUES (?1, ?2, ?2)
             ON CONFLICT(org_id) DO NOTHING"
        ))
        .bind(org_id)
        .bind(format!("org-{org_id}"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, status, source, org_id) VALUES (?1, 'active', 'auto', ?2)
             ON CONFLICT(project_id) DO UPDATE SET org_id = excluded.org_id"
        ))
        .bind(project_id)
        .bind(org_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn set_project_platform(pool: &crate::db::DbPool, project_id: i64, platform: &str) {
        sqlx::query(sql!(
            "UPDATE projects SET platform = ?1 WHERE project_id = ?2"
        ))
        .bind(platform)
        .bind(project_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_projects_empty() {
        let pool = open_test_db().await;
        let projects = list_projects(&pool, ORG_A, None, None, None).await.unwrap();
        assert!(projects.is_empty());
    }

    #[tokio::test]
    async fn list_projects_multiple() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_A).await;
        set_project_platform(&pool, 1, "rust").await;
        set_project_platform(&pool, 2, "python").await;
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
            Some("Error A"),
        )
        .await;
        insert_test_event(
            &pool,
            "e3",
            2,
            150,
            Some("fp2"),
            Some("warning"),
            Some("Warn B"),
        )
        .await;

        insert_test_issue(
            &pool,
            "fp1",
            1,
            Some("Error A"),
            Some("error"),
            100,
            200,
            2,
            "unresolved",
        )
        .await;
        insert_test_issue(
            &pool,
            "fp2",
            2,
            Some("Warn B"),
            Some("warning"),
            150,
            150,
            1,
            "unresolved",
        )
        .await;

        let projects = list_projects(&pool, ORG_A, None, None, None).await.unwrap();
        assert_eq!(projects.len(), 2);

        // Newest activity first, so project 1 (last_seen=200) comes first
        assert_eq!(projects[0].project_id, 1);
        assert_eq!(projects[0].event_count, 2);
        assert_eq!(projects[0].issue_count, 1);
        assert_eq!(projects[0].first_seen, Some(100));
        assert_eq!(projects[0].last_seen, Some(200));
        assert_eq!(projects[0].platforms, "rust");

        assert_eq!(projects[1].project_id, 2);
        assert_eq!(projects[1].event_count, 1);
        assert_eq!(projects[1].issue_count, 1);
        assert_eq!(projects[1].platforms, "python");
    }

    #[tokio::test]
    async fn list_projects_no_issues() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        insert_test_event(&pool, "e1", 1, 100, None, Some("error"), Some("Error")).await;

        let projects = list_projects(&pool, ORG_A, None, None, None).await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].issue_count, 0);
        assert_eq!(projects[0].event_count, 1);
    }

    // The list is driven by `projects`, not by the event aggregate: a project
    // that has never ingested anything still gets a row, with zeroed counts and
    // no first/last seen.
    #[tokio::test]
    async fn list_projects_includes_project_without_events() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_platform(&pool, 1, "go").await;

        let projects = list_projects(&pool, ORG_A, None, None, None).await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_id, 1);
        assert_eq!(projects[0].event_count, 0);
        assert_eq!(projects[0].issue_count, 0);
        assert_eq!(projects[0].first_seen, None);
        assert_eq!(projects[0].last_seen, None);
        assert_eq!(projects[0].platforms, "go");
    }

    // `insert_test_event` stores platform `rust` on every event.
    #[tokio::test]
    async fn list_projects_reads_platform_from_the_project_not_its_events() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_A).await;
        set_project_platform(&pool, 1, "python").await;
        insert_test_event(&pool, "e1", 1, 100, None, None, None).await;
        insert_test_event(&pool, "e2", 2, 200, None, None, None).await;

        let projects = list_projects(&pool, ORG_A, Some("project_id"), None, None)
            .await
            .unwrap();
        assert_eq!(projects[0].project_id, 2);
        assert!(
            projects[0].platforms.is_empty(),
            "a NULL column stays empty"
        );
        assert_eq!(projects[1].project_id, 1);
        assert_eq!(projects[1].platforms, "python");
    }

    #[tokio::test]
    async fn list_projects_sorts_by_first_seen() {
        let pool = open_test_db().await;
        for pid in 1..=4 {
            set_project_org(&pool, pid, ORG_A).await;
        }
        // Later events must not move a project's first_seen.
        insert_test_event(&pool, "p1a", 1, 100, None, None, None).await;
        insert_test_event(&pool, "p1b", 1, 900, None, None, None).await;
        insert_test_event(&pool, "p2a", 2, 300, None, None, None).await;
        insert_test_event(&pool, "p3a", 3, 200, None, None, None).await;
        insert_test_event(&pool, "p3b", 3, 250, None, None, None).await;

        for since in [None, Some(150)] {
            let projects = list_projects(&pool, ORG_A, Some("first_seen"), None, since)
                .await
                .unwrap();
            let got: Vec<(u64, Option<i64>)> = projects
                .iter()
                .map(|p| (p.project_id, p.first_seen))
                .collect();
            assert_eq!(
                got,
                vec![(2, Some(300)), (3, Some(200)), (1, Some(100)), (4, None)],
                "since {since:?}"
            );
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn list_query_plan_stays_on_event_indexes() {
        let pool = open_test_db().await;
        for pid in 1..=5 {
            set_project_org(&pool, pid, ORG_A).await;
        }
        sqlx::query(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 5000)
             INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, received_at, platform)
             SELECT 'plan-' || x,
                    CASE x % 4 WHEN 0 THEN 'event' WHEN 1 THEN 'session' WHEN 2 THEN 'check_in' ELSE 'transaction' END,
                    1 + x % 5, 'testkey', 1000 + x, 1000 + x, 'native'
             FROM seq",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::db::sqlite_analyze(&pool).await.unwrap();

        // With STAT4 and a bound `since`, a large table plans the aggregate on
        // idx_events_project_time; without item_type there it reads table rows.
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_index_info('idx_events_project_time')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(cols, ["project_id", "timestamp", "item_type"]);

        let cases: [(&[i64], Option<&str>, Option<i64>); 4] = [
            (&[], None, None),
            (&[ORG_A], Some("first_seen"), Some(3000)),
            (&[ORG_A, ORG_B], Some("events"), None),
            (&[], Some("project_id"), Some(3000)),
        ];
        for (org_ids, sort, since) in cases {
            let sql = build_list_query(org_ids, sort, since).into_string();
            let mut q = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")));
            if let Some(ts) = since {
                q = q.bind(ts).bind(ts);
            }
            for id in org_ids {
                q = q.bind(*id);
            }
            let plan: Vec<(i64, i64, String)> = q
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .map(|r| (r.get(0), r.get(1), r.get(3)))
                .collect();
            let ctx = format!("{org_ids:?} {sort:?} {since:?}: {plan:#?}");

            let subqueries: Vec<i64> = plan
                .iter()
                .filter(|(_, _, d)| d.starts_with("CORRELATED SCALAR SUBQUERY"))
                .map(|(id, _, _)| *id)
                .collect();
            assert!(!subqueries.is_empty(), "{ctx}");
            for sub in subqueries {
                assert!(
                    plan.iter().any(|(_, parent, d)| *parent == sub
                        && d.starts_with("SEARCH events")
                        && d.contains("idx_events_project_time")),
                    "first_seen must seek idx_events_project_time; {ctx}"
                );
            }
            for (_, _, d) in plan
                .iter()
                .filter(|(_, _, d)| d.starts_with("SCAN events") || d.starts_with("SEARCH events"))
            {
                assert!(d.contains("COVERING INDEX"), "{d}; {ctx}");
            }
            for (_, parent, _) in plan.iter().filter(|(_, _, d)| d.contains("TEMP B-TREE")) {
                assert!(
                    !plan.iter().any(|(_, p, d)| p == parent
                        && (d.starts_with("SCAN events") || d.starts_with("SEARCH events"))),
                    "no temp b-tree over events; {ctx}"
                );
            }
        }
    }

    // A project that has never received an event has nothing meaningful to sort
    // on, so it stays at the bottom whatever column is picked -- including the
    // id sort, where its high id would otherwise put it on top.
    #[tokio::test]
    async fn list_projects_sorts_never_seen_projects_last() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_A).await;
        insert_test_event(&pool, "e1", 1, 100, None, None, None).await;

        for sort in [None, Some("project_id"), Some("first_seen"), Some("events")] {
            let projects = list_projects(&pool, ORG_A, sort, None, None).await.unwrap();
            assert_eq!(
                projects.last().unwrap().project_id,
                2,
                "empty project should sort last for {sort:?}"
            );
        }
    }

    // A project whose only events fall outside the period stays listed, but its
    // period-scoped counts are zero and `last_seen` is empty; `first_seen` is
    // all-time so it survives.
    #[tokio::test]
    async fn list_projects_includes_dormant_project_for_period() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_A).await;
        let now = chrono::Utc::now().timestamp();
        insert_test_event(&pool, "old", 1, now - 86_400 * 30, None, None, None).await;
        insert_test_event(&pool, "new", 2, now - 60, None, None, None).await;

        let projects = list_projects(&pool, ORG_A, None, None, Some(now - 3600))
            .await
            .unwrap();
        assert_eq!(projects.len(), 2);
        // Active project sorts above the dormant one (NULL last_seen orders last).
        assert_eq!(projects[0].project_id, 2);
        assert_eq!(projects[0].event_count, 1);

        assert_eq!(projects[1].project_id, 1);
        assert_eq!(projects[1].event_count, 0);
        assert_eq!(projects[1].last_seen, None);
        assert_eq!(projects[1].first_seen, Some(now - 86_400 * 30));
    }

    #[tokio::test]
    async fn list_projects_counts_issues_seen_in_the_period() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        insert_test_issue(&pool, "old", 1, None, None, 100, 200, 1, "unresolved").await;
        insert_test_issue(&pool, "new", 1, None, None, 100, 900, 1, "unresolved").await;

        for (since, count) in [(Some(500), 1), (None, 2)] {
            let projects = list_projects(&pool, ORG_A, None, None, since)
                .await
                .unwrap();
            assert_eq!(projects[0].issue_count, count, "since {since:?}");
        }
    }

    #[tokio::test]
    async fn list_projects_is_scoped_to_org() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_B).await;
        insert_test_event(&pool, "e1", 1, 100, Some("fp1"), Some("error"), Some("A")).await;
        insert_test_event(&pool, "e2", 2, 100, Some("fp2"), Some("error"), Some("B")).await;
        let only_a = list_projects(&pool, ORG_A, None, None, None).await.unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].project_id, 1);
        assert_eq!(only_a[0].org_id, ORG_A);
    }

    // The cross-org list is the union of the caller's orgs and nothing else.
    #[tokio::test]
    async fn list_projects_for_orgs_returns_the_union() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_B).await;
        set_project_org(&pool, 3, 7).await;

        let both = list_projects_for_orgs(&pool, vec![ORG_A, ORG_B], None, None, None)
            .await
            .unwrap();
        let mut ids: Vec<u64> = both.iter().map(|p| p.project_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);

        // Duplicates and ordering in the input must not change the result.
        let dup = list_projects_for_orgs(&pool, vec![ORG_B, ORG_A, ORG_A], None, None, None)
            .await
            .unwrap();
        assert_eq!(dup.len(), 2);
    }

    // Fail closed: no memberships must mean no projects, never every project.
    #[tokio::test]
    async fn list_projects_for_orgs_denies_on_empty_scope() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        let none = list_projects_for_orgs(&pool, Vec::new(), None, None, None)
            .await
            .unwrap();
        assert!(none.is_empty(), "an empty org set must list nothing");
    }

    // Exercises the generated `?1..?n` placeholders with the time filter binding at
    // ?n+1. Wrong bind positions are invisible on SQLite and fatal on PostgreSQL.
    #[tokio::test]
    async fn list_projects_for_orgs_binds_since_after_the_org_ids() {
        let pool = open_test_db().await;
        let now = chrono::Utc::now().timestamp();
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_B).await;
        set_project_org(&pool, 3, 7).await;
        insert_test_event(&pool, "recent", 1, now, Some("fp1"), Some("error"), None).await;
        insert_test_event(
            &pool,
            "old",
            2,
            now - 86_400 * 30,
            Some("fp2"),
            Some("error"),
            None,
        )
        .await;

        let since = now - 86_400;
        let listed = list_projects_for_orgs(&pool, vec![ORG_A, ORG_B, 7], None, None, Some(since))
            .await
            .unwrap();

        // All three projects still appear (the list is driven from `projects`), but
        // only the one with an in-window event carries a count.
        assert_eq!(listed.len(), 3);
        let p1 = listed.iter().find(|p| p.project_id == 1).unwrap();
        let p2 = listed.iter().find(|p| p.project_id == 2).unwrap();
        assert_eq!(p1.event_count, 1, "in-window event must be counted");
        assert_eq!(p2.event_count, 0, "out-of-window event must not be counted");
    }

    // ORG_A is the system org, which migrations pre-seed with its own name, so this
    // uses a helper-created org to prove the label comes from `organizations`.
    #[tokio::test]
    async fn list_projects_carries_the_org_label() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_B).await;
        let listed = list_projects_for_orgs(&pool, vec![ORG_B], None, None, None)
            .await
            .unwrap();
        assert_eq!(listed[0].org_id, ORG_B);
        assert_eq!(listed[0].org_name, format!("org-{ORG_B}"));
    }

    // Two callers whose entitlements differ must never share a cache entry, and two
    // callers with the same entitlements (in any order) must share exactly one.
    #[tokio::test]
    async fn cache_key_isolates_distinct_membership_sets() {
        let pool = open_test_db().await;
        let cache: ProjectListCache = Default::default();
        set_project_org(&pool, 1, ORG_A).await;
        set_project_org(&pool, 2, ORG_B).await;

        let a_only =
            list_projects_cached(&pool, &cache, OrgScope::orgs(vec![ORG_A]), None, None, None)
                .await
                .unwrap();
        let both = list_projects_cached(
            &pool,
            &cache,
            OrgScope::orgs(vec![ORG_A, ORG_B]),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(a_only.len(), 1, "the narrower caller must not see org B");
        assert_eq!(both.len(), 2);
        assert_eq!(cache.len(), 2, "distinct scopes must not collide");

        // Same set, different input order: canonicalization must hit the same entry.
        let reordered = list_projects_cached(
            &pool,
            &cache,
            OrgScope::orgs(vec![ORG_B, ORG_A]),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(reordered.len(), 2);
        assert_eq!(cache.len(), 2, "reordered ids must reuse the cached entry");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn create_project_stores_org_id() {
        let pool = open_test_db().await;
        sqlx::query(
            "INSERT INTO organizations (org_id, slug, name) VALUES (5, 'test-org', 'Test Org')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (project_id, _key) = create_project(&pool, 5, "My Project", Some("rust"))
            .await
            .unwrap();
        let row = sqlx::query("SELECT org_id FROM projects WHERE project_id = ?1")
            .bind(project_id as i64)
            .fetch_one(&pool)
            .await
            .unwrap();
        let stored_org: i64 = row.get(0);
        assert_eq!(stored_org, 5);
    }

    #[tokio::test]
    async fn create_project_ignores_ids_above_the_cap() {
        let pool = open_test_db().await;
        for id in [5, i64::MAX] {
            sqlx::query(sql!(
                "INSERT INTO projects (project_id, status, source, org_id) VALUES (?1, 'active', 'manual', 1)"
            ))
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let (first, _key) = create_project(&pool, 1, "a", None).await.unwrap();
        assert_eq!(first, 6);
        let (second, _key) = create_project(&pool, 1, "b", None).await.unwrap();
        assert_eq!(second, 7);
    }

    #[tokio::test]
    async fn create_project_continues_past_an_id_at_the_cap() {
        let pool = open_test_db().await;
        ensure_project_key(&pool, MAX_AUTO_PROVISION_ID, "capkey")
            .await
            .unwrap();
        for (name, offset) in [("a", 1), ("b", 2)] {
            let (id, _key) = create_project(&pool, 1, name, None).await.unwrap();
            assert_eq!(id, MAX_AUTO_PROVISION_ID + offset);
        }
    }

    #[tokio::test]
    async fn create_project_name_and_platform_are_bounded() {
        let pool = open_test_db().await;
        let (fits, long) = ("é".repeat(200), "é".repeat(201));

        let err = create_project(&pool, 1, &long, None).await.unwrap_err();
        assert_eq!(err.to_string(), "name must be at most 200 characters");
        let err = create_project(&pool, 1, "svc", Some(&long))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "platform must be at most 200 characters");
        create_project(&pool, 1, &fits, Some(&fits)).await.unwrap();
    }

    #[tokio::test]
    async fn synced_inactive_key_is_skipped_and_stale_row_removed() {
        let pool = open_test_db().await;
        upsert_synced_project(&pool, 77, "svc", 1).await.unwrap();
        let stale = "0123456789abcdef0123456789abcdef";
        let fresh = "fedcba9876543210fedcba9876543210";
        let count = |key: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sql!(
                    "SELECT COUNT(*) FROM project_keys WHERE public_key = ?1"
                ))
                .bind(key)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        upsert_synced_key(&pool, 77, stale, None, true)
            .await
            .unwrap();
        assert_eq!(count(stale).await, 1);
        upsert_synced_key(&pool, 77, stale, None, false)
            .await
            .unwrap();
        assert_eq!(
            count(stale).await,
            0,
            "inactive upstream key must be removed"
        );

        upsert_synced_key(&pool, 77, fresh, None, false)
            .await
            .unwrap();
        assert_eq!(
            count(fresh).await,
            0,
            "inactive upstream key must not be imported"
        );
    }

    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test]
    async fn concurrent_create_project_gets_distinct_ids() {
        let pool = open_test_db().await;
        let results = futures::future::join_all(
            (0..8).map(|i| create_project(&pool, 1, if i % 2 == 0 { "a" } else { "b" }, None)),
        )
        .await;
        let mut ids: Vec<u64> = results
            .into_iter()
            .map(|r| r.expect("create_project").0)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=8).collect::<Vec<u64>>());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_project_waits_for_a_concurrent_writer() {
        let (_db, a, b) = crate::db::two_writer_pools("create-project-lock").await;
        let writer = crate::db::hold_write_lock(
            &b,
            "INSERT INTO projects (project_id, status, source, org_id) VALUES (500, 'active', 'manual', 1)",
            std::time::Duration::from_millis(100),
        )
        .await;

        let (project_id, _key) = create_project(&a, 1, "svc", None).await.unwrap();
        writer.await.unwrap();
        assert_eq!(project_id, 501, "must read after the other writer's commit");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn create_project_stores_platform_on_the_project_not_the_key() {
        let pool = open_test_db().await;
        let (project_id, _key) = create_project(&pool, 1, "svc", Some("rust")).await.unwrap();
        let platform: Option<String> =
            sqlx::query_scalar("SELECT platform FROM projects WHERE project_id = ?1")
                .bind(project_id as i64)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(platform.as_deref(), Some("rust"));
        let label: Option<String> =
            sqlx::query_scalar("SELECT label FROM project_keys WHERE project_id = ?1")
                .bind(project_id as i64)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(label, None);
        let info = get_project_info(&pool, project_id).await.unwrap().unwrap();
        assert_eq!(info.platform.as_deref(), Some("rust"));
    }

    #[tokio::test]
    async fn resync_leaves_a_moved_project() {
        let pool = open_test_db().await;
        let sentry_org = upsert_organization(&pool, "sentry-org", None)
            .await
            .unwrap();
        let team = upsert_organization(&pool, "team", None).await.unwrap() as i64;
        upsert_synced_project(&pool, 501, "svc", sentry_org)
            .await
            .unwrap();
        insert_alerting_rows(&pool, 501, sentry_org as i64).await;
        assert!(move_project_to_org(&pool, 501, sentry_org as i64, team)
            .await
            .unwrap());

        upsert_synced_project(&pool, 501, "svc renamed", sentry_org)
            .await
            .unwrap();

        assert_eq!(alerting_rows(&pool, 501).await, (team, team, team, 0));
        let info = get_project_info(&pool, 501).await.unwrap().unwrap();
        assert_eq!(info.name.as_deref(), Some("svc renamed"));
    }

    #[tokio::test]
    async fn resync_places_a_system_org_project() {
        use crate::orgs::SYSTEM_ORG_ID;
        let pool = open_test_db().await;
        set_project_org(&pool, 502, SYSTEM_ORG_ID).await;
        insert_alerting_rows(&pool, 502, SYSTEM_ORG_ID).await;
        let sentry_org = upsert_organization(&pool, "sentry-org", None)
            .await
            .unwrap();

        upsert_synced_project(&pool, 502, "svc", sentry_org)
            .await
            .unwrap();

        let org = sentry_org as i64;
        assert_eq!(alerting_rows(&pool, 502).await, (org, org, org, 0));
    }

    #[tokio::test]
    async fn resync_into_the_default_org_keeps_links() {
        use crate::orgs::SYSTEM_ORG_ID;
        let pool = open_test_db().await;
        let default_org = SYSTEM_ORG_ID as u64;
        upsert_synced_project(&pool, 503, "svc", default_org)
            .await
            .unwrap();
        insert_alerting_rows(&pool, 503, SYSTEM_ORG_ID).await;

        upsert_synced_project(&pool, 503, "svc", default_org)
            .await
            .unwrap();

        assert_eq!(
            alerting_rows(&pool, 503).await,
            (SYSTEM_ORG_ID, SYSTEM_ORG_ID, SYSTEM_ORG_ID, 1)
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn move_project_carries_alerts_and_unlinks_integrations() {
        use sqlx::Row;
        let pool = open_test_db().await;
        set_project_org(&pool, 700, ORG_A).await;
        sqlx::query("INSERT INTO organizations (org_id, slug, name) VALUES (?1, ?1, ?1)")
            .bind(ORG_B)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO alert_rules (org_id, project_id, trigger_kind) VALUES (?1, 700, 'threshold')",
        )
        .bind(ORG_A)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO digest_schedules (org_id, project_id, interval_secs) VALUES (?1, 700, 3600)",
        )
        .bind(ORG_A)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO integrations (id, name, kind, url) VALUES (1, 'i1', 'webhook', 'http://x')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO project_integrations (project_id, integration_id) VALUES (700, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO integration_exclusions (org_id, integration_id, project_id) VALUES (?1, 1, 700)",
        )
        .bind(ORG_A)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO notification_delivery_queue \
             (org_id, project_id, integration_id, payload, last_error, created_at, next_attempt_at) \
             VALUES (?1, 700, 1, '{}', 'boom', 1000, 1000)",
        )
        .bind(ORG_A)
        .execute(&pool)
        .await
        .unwrap();

        let moved = move_project_to_org(&pool, 700, ORG_A, ORG_B).await.unwrap();
        assert!(moved);

        let porg: i64 = sqlx::query("SELECT org_id FROM projects WHERE project_id = 700")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(porg, ORG_B, "project org must follow the move");
        let arorg: i64 = sqlx::query("SELECT org_id FROM alert_rules WHERE project_id = 700")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(arorg, ORG_B, "alert_rules org must follow the move");
        let dsorg: i64 = sqlx::query("SELECT org_id FROM digest_schedules WHERE project_id = 700")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(dsorg, ORG_B, "digest_schedules org must follow the move");
        let pi: i64 =
            sqlx::query("SELECT COUNT(*) FROM project_integrations WHERE project_id = 700")
                .fetch_one(&pool)
                .await
                .unwrap()
                .get(0);
        assert_eq!(pi, 0, "notification integrations must be unlinked on move");
        let queued: i64 =
            sqlx::query("SELECT COUNT(*) FROM notification_delivery_queue WHERE project_id = 700")
                .fetch_one(&pool)
                .await
                .unwrap()
                .get(0);
        assert_eq!(
            queued, 0,
            "a queued delivery belongs to the org that no longer owns the project"
        );
        let excl: i64 =
            sqlx::query("SELECT COUNT(*) FROM integration_exclusions WHERE project_id = 700")
                .fetch_one(&pool)
                .await
                .unwrap()
                .get(0);
        assert_eq!(excl, 0, "exclusions name integrations the project has lost");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn move_project_conflict_when_from_org_mismatch() {
        use sqlx::Row;
        let pool = open_test_db().await;
        set_project_org(&pool, 701, ORG_A).await;
        sqlx::query("INSERT INTO organizations (org_id, slug, name) VALUES (?1, ?1, ?1)")
            .bind(ORG_B)
            .execute(&pool)
            .await
            .unwrap();

        // Claim the project is in ORG_B when it is actually in ORG_A: no-op.
        let moved = move_project_to_org(&pool, 701, ORG_B, 999).await.unwrap();
        assert!(!moved, "mismatched from_org must not move");

        let porg: i64 = sqlx::query("SELECT org_id FROM projects WHERE project_id = 701")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(porg, ORG_A, "project must stay put on conflict");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn list_unassigned_projects_returns_system_org_only() {
        use crate::orgs::SYSTEM_ORG_ID;
        let pool = open_test_db().await;
        // project 600 stays in SYSTEM_ORG_ID=1 (the default)
        sqlx::query("INSERT INTO projects (project_id, status, source, org_id) VALUES (600, 'active', 'auto', ?1)")
            .bind(SYSTEM_ORG_ID)
            .execute(&pool)
            .await
            .unwrap();
        // project 601 belongs to a real org (org_id=99) -- must be excluded
        sqlx::query("INSERT OR IGNORE INTO organizations (org_id, slug, name) VALUES (99, 'real-org-99', 'Real Org 99')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO projects (project_id, status, source, org_id) VALUES (601, 'active', 'auto', 99)")
            .execute(&pool)
            .await
            .unwrap();

        let unassigned = list_unassigned_projects(&pool).await.unwrap();
        let ids: Vec<i64> = unassigned.iter().map(|p| p.project_id).collect();
        assert!(ids.contains(&600), "project 600 must appear");
        assert!(!ids.contains(&601), "project 601 must be excluded");
    }

    /// Ensures delete_project_key won't cross project boundaries.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn delete_project_key_respects_project_scope() {
        use sqlx::Row;
        let pool = open_test_db().await;
        set_project_org(&pool, 10, ORG_A).await;
        set_project_org(&pool, 20, ORG_B).await;
        let key_a = create_project_key(&pool, 10, None).await.unwrap();
        let key_b = create_project_key(&pool, 20, None).await.unwrap();

        // Cross-org attempt: project 10 tries to delete key_b (owned by project 20).
        let affected = delete_project_key(&pool, 10, &key_b).await.unwrap();
        assert_eq!(affected, 0, "cross-project delete must affect 0 rows");

        // key_b must still exist.
        let count: i64 = sqlx::query("SELECT COUNT(*) FROM project_keys WHERE public_key = ?1")
            .bind(&key_b)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            count, 1,
            "key_b must still exist after rejected cross-project delete"
        );

        // Legitimate delete still works.
        let affected = delete_project_key(&pool, 10, &key_a).await.unwrap();
        assert_eq!(affected, 1);
    }

    /// Fails if a new `project_id`-bearing table is added without being wired
    /// into `delete_project` (via `PROJECT_SCOPED_TABLES`), which would orphan
    /// its rows on project deletion.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn delete_project_covers_all_project_scoped_tables() {
        use sqlx::Row;
        let pool = open_test_db().await;
        let rows = sqlx::query(
            "SELECT DISTINCT m.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type='table' AND p.name='project_id'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        for row in &rows {
            let table: String = row.get(0);
            assert!(
                table == "projects" || PROJECT_SCOPED_TABLES.contains(&table.as_str()),
                "table `{table}` has a project_id column but is not in PROJECT_SCOPED_TABLES; \
                 add it (and a delete_project case) or it will orphan rows"
            );
        }
    }

    /// The standalone path (chunked pre-deletes + final transactional cascade)
    /// must leave no rows behind in any table the project touches.
    #[tokio::test]
    async fn delete_project_removes_events_and_attachments() {
        let pool = open_test_db().await;
        set_project_org(&pool, 77, ORG_A).await;

        insert_test_event(&pool, "ev1", 77, 1000, Some("fp77"), Some("error"), None).await;
        insert_test_event(&pool, "ev2", 77, 1000, Some("fp77"), Some("error"), None).await;
        insert_test_issue(
            &pool,
            "fp77",
            77,
            Some("t"),
            Some("error"),
            0,
            0,
            2,
            "unresolved",
        )
        .await;

        sqlx::query(sql!(
            "INSERT INTO attachments (event_id, filename, data) VALUES ('ev1', 'a.txt', ?1)"
        ))
        .bind(&b"blob"[..])
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO logs (payload, project_id, public_key, timestamp) VALUES (?1, 77, 'k', 0)"
        ))
        .bind(&b"{}"[..])
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO spans (span_id, project_id, public_key, timestamp) VALUES ('s1', 77, 'k', 0)"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO metrics (project_id, timestamp, mri, metric_type) VALUES (77, 0, 'm', 'c')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO project_keys (public_key, project_id) VALUES ('key77', 77)"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sql!(
            "INSERT INTO project_retention (project_id, category, days) VALUES (77, 'logs', 7)"
        ))
        .execute(&pool)
        .await
        .unwrap();

        delete_project(&pool, 77).await.unwrap();

        for table in [
            "events",
            "event_payloads",
            "attachments",
            "logs",
            "spans",
            "metrics",
            "issues",
            "project_keys",
            "project_retention",
            "projects",
        ] {
            let n: i64 =
                sqlx::query_scalar(crate::db::dyn_sql(&format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(n, 0, "table `{table}` should be empty after delete_project");
        }
    }

    #[test]
    fn nav_cache_fresh_within_ttl_is_hit() {
        assert!(nav_cache_fresh(
            Duration::from_secs(5),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn nav_cache_stale_past_ttl_is_miss() {
        assert!(!nav_cache_fresh(
            Duration::from_secs(31),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn nav_cache_at_ttl_boundary_is_miss() {
        assert!(!nav_cache_fresh(
            Duration::from_secs(30),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn nav_cache_absent_entry_is_miss() {
        let cache: NavCountsCache = Arc::new(DashMap::new());
        let fresh_hit = cache
            .get(&42)
            .is_some_and(|e| nav_cache_fresh(e.1.elapsed(), Duration::from_secs(30)));
        assert!(!fresh_hit, "absent project_id must not be a cache hit");
    }

    #[tokio::test]
    async fn a_delete_over_one_chunk_pauses() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        bulk_insert_error_events(&pool, OVER_ONE_CHUNK, 100, "fp-bulk").await;

        let start = Instant::now();
        delete_project(&pool, 1).await.unwrap();
        assert_eq!(count_rows(&pool, "events").await, 0);
        assert!(start.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn tag_rows_are_deleted_in_chunks() {
        let pool = open_test_db().await;
        set_project_org(&pool, 1, ORG_A).await;
        bulk_insert_tag_values(&pool, 1, "fp", "request_id", OVER_ONE_CHUNK).await;

        let start = Instant::now();
        delete_project(&pool, 1).await.unwrap();
        assert_eq!(count_rows(&pool, "issue_tag_values").await, 0);
        assert!(start.elapsed() >= Duration::from_millis(100));
    }
}
