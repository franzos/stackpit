use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;

use crate::extractors::ReadPool;
use crate::html::chrome::PageChrome;
use crate::html::release_health::ReleaseHealthRow;
use crate::html::render_template;
use crate::html::utils::{Chrome, ListParams};
use crate::orgs::extractor::ActiveOrg;
use crate::queries;
use crate::queries::types::{IssueFilter, Page, PagedResult};
use crate::queries::{IssueSummary, ProjectNavCounts};
use crate::server::AppState;

use super::HtmlError;

// askama needs the filters in scope for template derivation
#[allow(unused_imports)]
use crate::html::filters;

#[derive(Template)]
#[template(path = "release_detail.html")]
struct ReleaseDetailTemplate {
    project_id: u64,
    version: String,
    health: Option<ReleaseHealthRow>,
    issues: PagedResult<IssueSummary>,
    nav: ProjectNavCounts,
    chrome: PageChrome,
}

pub async fn handler(
    active: ActiveOrg,
    State(state): State<AppState>,
    ReadPool(pool): ReadPool,
    Chrome(chrome): Chrome,
    Path((project_id, version)): Path<(u64, String)>,
    Query(params): Query<ListParams>,
) -> Result<axum::response::Response, HtmlError> {
    crate::orgs::extractor::require_project_scope(&active, &pool, project_id as i64)
        .await
        .map_err(|_| HtmlError(StatusCode::NOT_FOUND, "Not found".into()))?;

    let stored_release = if version == "(no release)" {
        ""
    } else {
        version.as_str()
    };
    let health = queries::releases::get_release_health(
        &pool,
        project_id,
        None,
        queries::releases::ReleaseHealthSort::Release,
        Some(stored_release),
    )
    .await
    .unwrap_or_default()
    .pop()
    .map(ReleaseHealthRow::from);

    // Distinct error groups (issues) seen with this release.
    let filter = IssueFilter {
        item_type: Some("event".to_string()),
        release: Some(version.clone()),
        ..Default::default()
    };
    let page = Page::new(params.page.offset, params.page.limit.or(Some(50)));
    let issues = queries::issues::list_issues(&pool, project_id, &filter, &page, None).await?;

    let nav = state.nav_counts(project_id).await;

    let tmpl = ReleaseDetailTemplate {
        project_id,
        version,
        health,
        issues,
        nav,
        chrome,
    };
    Ok(render_template(&tmpl))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::LanguageIdentifier;
    use unic_langid::langid;

    fn sample_health() -> ReleaseHealthRow {
        ReleaseHealthRow {
            release: "app@4646cc9bb4e8629a3f34c75b152f2abe1da1082a".into(),
            total_sessions: 73,
            ok_count: 68,
            crashed_count: 0,
            errored_count: 5,
            crash_free_sessions: Some(100.0),
            error_free_sessions: Some(93.15),
            crash_free_users: Some(100.0),
        }
    }

    fn empty_issues() -> PagedResult<IssueSummary> {
        PagedResult {
            items: Vec::new(),
            total: 0,
            offset: 0,
            limit: 50,
            total_capped: false,
        }
    }

    fn chrome_for(locale: LanguageIdentifier) -> PageChrome {
        PageChrome::new(String::new(), locale, "/web/projects/1/".into())
    }

    // Renders in both tested locales with and without health, and must not leak
    // an unresolved Fluent key (new keys fall back to en).
    #[test]
    fn release_detail_renders_without_missing_keys() {
        for lang in [langid!("en"), langid!("de")] {
            for health in [Some(sample_health()), None] {
                let tmpl = ReleaseDetailTemplate {
                    project_id: 1,
                    version: "app@4646cc9bb4e8629a3f34c75b152f2abe1da1082a".into(),
                    health,
                    issues: empty_issues(),
                    nav: ProjectNavCounts::default(),
                    chrome: chrome_for(lang.clone()),
                };
                let out = tmpl.render().expect("render");
                assert!(
                    !out.contains(crate::i18n::MISSING_PREFIX),
                    "missing localization key for {lang} in release_detail render"
                );
            }
        }
    }

    #[tokio::test]
    async fn health_for_one_release_is_found_past_200() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        sqlx::query(crate::db::sql!(
            "INSERT INTO projects (project_id, org_id, name) VALUES (1, 1, 'p')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(crate::db::sql!(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 250)
             INSERT INTO session_aggregates (project_id, release, environment, day_bucket, sessions_total, first_seen, last_seen)
             SELECT 1, 'app@1.0.' || x, 'prod', 0, 7000 + x, 0, 0 FROM seq"
        ))
        .execute(&pool)
        .await
        .unwrap();
        crate::queries::test_helpers::insert_test_session_aggregate(&pool, 1, "", 0).await;

        for (version, sessions) in [("app@1.0.1", 7001), ("(no release)", 1)] {
            let (state, _chans) = AppState::for_test(pool.clone());
            let resp = handler(
                ActiveOrg::bare(1, None),
                State(state),
                ReadPool(pool.clone()),
                Chrome(chrome_for(langid!("en"))),
                Path((1, version.to_string())),
                Query(serde_urlencoded::from_str("").unwrap()),
            )
            .await
            .unwrap();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(
                body.contains(&format!("<dd class=\"text-tabular\">{sessions}</dd>")),
                "{version}: {body}"
            );
        }
    }
}
