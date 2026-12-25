use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};

use crate::domain::IssueStatus;
use crate::extractors::ProjectPath;
use crate::html::utils::{parse_tag, parse_trace, period_to_timestamp};
use crate::html::{html_error, HtmlError};
use crate::orgs::extractor::{require_project_owner, ActiveOrg};
use crate::queries;
use crate::queries::types::{EventFilter, IssueFilter};
use crate::server::AppState;
use crate::util::run_to_completion;

pub struct BulkForm {
    action: String,
    mode: String,
    ids: Vec<String>,
    query: Option<String>,
    level: Option<String>,
    status: Option<String>,
    item_type: Option<String>,
    trace: Option<String>,
    release: Option<String>,
    environment: Option<String>,
    tag: Option<String>,
    project_id: Option<u64>,
    period: Option<String>,
}

impl BulkForm {
    fn parse(body: &[u8]) -> Result<Self, String> {
        let mut action = None;
        let mut mode = None;
        let mut ids = Vec::new();
        let mut query = None;
        let mut level = None;
        let mut status = None;
        let mut item_type = None;
        let mut trace = None;
        let mut release = None;
        let mut environment = None;
        let mut tag = None;
        let mut project_id = None;
        let mut period = None;

        for (key, val) in form_urlencoded::parse(body) {
            match key.as_ref() {
                "action" => action = Some(val.into_owned()),
                "mode" => mode = Some(val.into_owned()),
                "ids" => {
                    let v = val.trim();
                    if !v.is_empty() {
                        ids.push(v.to_string());
                    }
                }
                "query" => query = Some(val.into_owned()),
                "level" => level = Some(val.into_owned()),
                "status" => status = Some(val.into_owned()),
                "item_type" => item_type = Some(val.into_owned()),
                "trace" => trace = Some(val.into_owned()),
                "release" => release = Some(val.into_owned()),
                "environment" => environment = Some(val.into_owned()),
                "tag" => tag = Some(val.into_owned()),
                "project_id" => project_id = parse_project_id(&val)?,
                "period" => period = Some(val.into_owned()),
                _ => {}
            }
        }

        Ok(BulkForm {
            action: action.ok_or("missing field: action")?,
            mode: mode.ok_or("missing field: mode")?,
            ids,
            query,
            level,
            status,
            item_type,
            trace,
            release,
            environment,
            tag,
            project_id,
            period,
        })
    }
}

/// Blank is no project; anything else has to parse, so a typo never widens a delete.
fn parse_project_id(raw: &str) -> Result<Option<u64>, String> {
    match raw.trim() {
        "" => Ok(None),
        id => id
            .parse()
            .map(Some)
            .map_err(|_| "invalid field: project_id".into()),
    }
}

fn opt(s: &Option<String>) -> Option<String> {
    s.as_ref().filter(|s| !s.is_empty()).cloned()
}

/// Splits a bulk form into either explicit ids or an all-matching filter.
/// `build_filter` is only evaluated in the all-matching arm.
fn resolve_targets<T>(
    form: BulkForm,
    build_filter: impl FnOnce(&BulkForm) -> T,
) -> (Option<Vec<String>>, Option<T>) {
    if form.mode == "all_matching" {
        let filter = build_filter(&form);
        (None, Some(filter))
    } else {
        (Some(form.ids), None)
    }
}

/// Shared Ok->redirect / Err->500 tail for the bulk query calls.
fn bulk_result_redirect(
    result: anyhow::Result<impl Sized>,
    redirect_to: &str,
) -> axum::response::Response {
    match result {
        Ok(_) => Redirect::to(redirect_to).into_response(),
        Err(err) => HtmlError::from(err).into_response(),
    }
}

/// [`queries::bulk::bulk_delete_events`] that finishes when the request is dropped.
async fn delete_events(
    state: &AppState,
    ids: Option<Vec<String>>,
    filter: Option<EventFilter>,
    project_id: Option<u64>,
    org_ids: Option<Vec<i64>>,
) -> anyhow::Result<u64> {
    let started = queries::bulk::delete_cutoff(&state.pool).await?;
    let pool = state.writer_pool.clone();
    run_to_completion(async move {
        queries::bulk::bulk_delete_events(
            &pool,
            ids.as_deref(),
            filter.as_ref(),
            project_id,
            org_ids.as_deref(),
            started,
        )
        .await
    })
    .await
}

/// Bulk delete for the global events view.
pub async fn events_bulk(
    State(state): State<AppState>,
    active: ActiveOrg,
    body: Bytes,
) -> axum::response::Response {
    let form = match BulkForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return html_error(StatusCode::BAD_REQUEST, &e),
    };

    if form.action != "delete" {
        return html_error(StatusCode::BAD_REQUEST, "Invalid action");
    }

    let project_id = form.project_id;
    let org_ids = match project_id {
        Some(pid) => {
            if let Err(r) = require_project_owner(&active, &state.pool, pid as i64).await {
                return r;
            }
            None
        }
        None => active.owned_org_ids(),
    };
    if org_ids.as_ref().is_some_and(Vec::is_empty) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let (ids, filter) = resolve_targets(form, |form| EventFilter {
        level: opt(&form.level),
        query: opt(&form.query),
        item_type: opt(&form.item_type),
        trace_id: form.trace.as_deref().and_then(parse_trace),
        since_ts: form.period.as_deref().and_then(period_to_timestamp),
        ..Default::default()
    });

    if let Some(ids) = &ids {
        match queries::bulk::any_event_outside_scope(
            &state.pool,
            ids,
            project_id,
            org_ids.as_deref(),
        )
        .await
        {
            Ok(false) => {}
            Ok(true) => {
                return html_error(
                    StatusCode::FORBIDDEN,
                    "The selection includes events you may not delete",
                )
            }
            Err(e) => return HtmlError::from(e).into_response(),
        }
    }

    let instance_wide = project_id.is_none() && org_ids.is_none();
    if instance_wide && filter.as_ref().is_some_and(EventFilter::is_unfiltered) {
        return html_error(
            StatusCode::BAD_REQUEST,
            "Set a filter before deleting all matching events",
        );
    }

    let result = delete_events(&state, ids, filter, project_id, org_ids).await;
    bulk_result_redirect(result, "/web/events/")
}

/// Bulk actions on issues -- delete, resolve, or ignore.
pub async fn issues_bulk(
    State(state): State<AppState>,
    active: ActiveOrg,
    ProjectPath(project_id): ProjectPath,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let form = match BulkForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return html_error(StatusCode::BAD_REQUEST, &e),
    };
    handle_issue_bulk(
        state,
        project_id,
        "event",
        form,
        &format!("/web/projects/{project_id}/"),
    )
    .await
}

async fn handle_issue_bulk(
    state: AppState,
    project_id: u64,
    item_type: &str,
    form: BulkForm,
    redirect_to: &str,
) -> axum::response::Response {
    let since = form
        .period
        .as_deref()
        .map(period_to_timestamp)
        .unwrap_or(None);

    let status = match form.action.as_str() {
        "delete" => None,
        "resolve" => Some(IssueStatus::Resolved),
        "ignore" => Some(IssueStatus::Ignored),
        _ => {
            return html_error(
                StatusCode::BAD_REQUEST,
                &format!("Invalid action '{}'", form.action),
            )
        }
    };

    let (fingerprints, filter) = resolve_targets(form, |form| IssueFilter {
        level: opt(&form.level),
        status: opt(&form.status),
        query: opt(&form.query),
        sort: None,
        item_type: Some(item_type.to_string()),
        release: opt(&form.release),
        environment: opt(&form.environment),
        tag: form.tag.as_deref().and_then(parse_tag),
    });

    let result = if let Some(status) = status {
        queries::bulk::bulk_update_issue_status(
            &state.writer_pool,
            fingerprints.as_deref(),
            filter.as_ref(),
            project_id,
            since,
            status,
        )
        .await
        .map(|_| ())
    } else {
        let started = match queries::bulk::delete_cutoff(&state.pool).await {
            Ok(started) => started,
            Err(e) => return HtmlError::from(e).into_response(),
        };
        let pool = state.writer_pool.clone();
        run_to_completion(async move {
            queries::bulk::bulk_delete_issues(
                &pool,
                fingerprints.as_deref(),
                filter.as_ref(),
                project_id,
                since,
                started,
            )
            .await
        })
        .await
        .map(|_| ())
    };
    bulk_result_redirect(result, redirect_to)
}

/// Bulk delete for user reports.
pub async fn user_reports_bulk(
    State(state): State<AppState>,
    active: ActiveOrg,
    ProjectPath(project_id): ProjectPath,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let form = match BulkForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return html_error(StatusCode::BAD_REQUEST, &e),
    };
    handle_event_type_bulk(
        state,
        project_id,
        "user_report",
        form,
        &format!("/web/projects/{project_id}/user-reports/"),
    )
    .await
}

/// Bulk delete for client reports.
pub async fn client_reports_bulk(
    State(state): State<AppState>,
    active: ActiveOrg,
    ProjectPath(project_id): ProjectPath,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let form = match BulkForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return html_error(StatusCode::BAD_REQUEST, &e),
    };
    handle_event_type_bulk(
        state,
        project_id,
        "client_report",
        form,
        &format!("/web/projects/{project_id}/client-reports/"),
    )
    .await
}

async fn handle_event_type_bulk(
    state: AppState,
    project_id: u64,
    item_type: &str,
    form: BulkForm,
    redirect_to: &str,
) -> axum::response::Response {
    if form.action != "delete" {
        return html_error(StatusCode::BAD_REQUEST, "Invalid action");
    }

    // Mirrors the list page's window so "all matching" deletes what the reader
    // was looking at, not every row of that type in the project.
    let (ids, filter) = resolve_targets(form, |form| EventFilter {
        project_id: Some(project_id),
        item_type: Some(item_type.to_string()),
        since_ts: form.period.as_deref().and_then(period_to_timestamp),
        ..Default::default()
    });

    let result = delete_events(&state, ids, filter, Some(project_id), None).await;
    bulk_result_redirect(result, redirect_to)
}

/// Bulk delete for monitor check-ins.
pub async fn monitor_checkins_bulk(
    State(state): State<AppState>,
    active: ActiveOrg,
    Path((project_id, slug)): Path<(u64, String)>,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }

    let form = match BulkForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return html_error(StatusCode::BAD_REQUEST, &e),
    };

    if form.action != "delete" {
        return html_error(StatusCode::BAD_REQUEST, "Invalid action");
    }

    let (ids, filter) = resolve_targets(form, |_| EventFilter {
        project_id: Some(project_id),
        monitor_slug: Some(slug.clone()),
        ..Default::default()
    });

    let Ok(slug) = askama::filters::urlencode_strict(slug);
    let redirect = format!("/web/projects/{project_id}/monitors/{slug}/");
    let result = delete_events(&state, ids, filter, Some(project_id), None).await;
    bulk_result_redirect(result, &redirect)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;
    use crate::db::{sql, DbPool};
    use crate::html::utils::{issue_filter_from_params, ListParams};
    use crate::ingest::models::ItemType;
    use crate::orgs::{Role, SYSTEM_ORG_ID};
    use crate::queries::test_helpers::*;
    use crate::queries::types::Page;

    /// Projects 10 and 11 in org A, 20 in org B, 30 in org C, 40 in the system org.
    struct Fixture {
        state: AppState,
        org_a: i64,
        org_b: i64,
        org_c: i64,
    }

    const ALL_EVENTS: [&str; 5] = ["a10", "a11", "b20", "c30", "s40"];

    impl Fixture {
        async fn new() -> Self {
            let pool = open_test_db().await;
            let mut orgs = Vec::new();
            for slug in ["bulk-a", "bulk-b", "bulk-c"] {
                let id: i64 = sqlx::query_scalar(sql!(
                    "INSERT INTO organizations (slug, name) VALUES (?1, ?1) RETURNING org_id"
                ))
                .bind(slug)
                .fetch_one(&pool)
                .await
                .unwrap();
                orgs.push(id);
            }
            for (project_id, org_id) in [
                (10i64, orgs[0]),
                (11, orgs[0]),
                (20, orgs[1]),
                (30, orgs[2]),
                (40, SYSTEM_ORG_ID),
            ] {
                sqlx::query(sql!(
                    "INSERT INTO projects (project_id, org_id) VALUES (?1, ?2)"
                ))
                .bind(project_id)
                .bind(org_id)
                .execute(&pool)
                .await
                .unwrap();
            }
            let fixture = Self {
                state: AppState::for_test(pool).0,
                org_a: orgs[0],
                org_b: orgs[1],
                org_c: orgs[2],
            };
            fixture.reset_events().await;
            fixture
        }

        fn pool(&self) -> &DbPool {
            &self.state.pool
        }

        /// One error event per project, named after its org and project.
        async fn reset_events(&self) {
            for table in ["event_payloads", "events"] {
                sqlx::query(crate::db::dyn_sql(&format!("DELETE FROM {table}")))
                    .execute(self.pool())
                    .await
                    .unwrap();
            }
            for id in ALL_EVENTS {
                let project_id = id[1..].parse().unwrap();
                insert_test_event(
                    self.pool(),
                    id,
                    project_id,
                    100,
                    None,
                    Some("error"),
                    Some("boom"),
                )
                .await;
            }
        }

        async fn events(&self) -> Vec<String> {
            self.sorted("SELECT event_id FROM events").await
        }

        async fn sorted(&self, query: &'static str) -> Vec<String> {
            let mut ids: Vec<String> = sqlx::query_scalar(query)
                .fetch_all(self.pool())
                .await
                .unwrap();
            ids.sort();
            ids
        }

        /// Session in org A; owns A and B, plain member of C.
        fn owner(&self) -> ActiveOrg {
            ActiveOrg::with_memberships(
                self.org_a,
                Some(Role::Owner),
                vec![
                    (self.org_a, Role::Owner),
                    (self.org_b, Role::Owner),
                    (self.org_c, Role::Member),
                    (SYSTEM_ORG_ID, Role::Owner),
                ],
            )
        }

        async fn events_bulk(&self, active: ActiveOrg, fields: &[(&str, &str)]) -> StatusCode {
            events_bulk(State(self.state.clone()), active, body("delete", fields))
                .await
                .status()
        }
    }

    fn superuser() -> ActiveOrg {
        ActiveOrg::with_memberships(SYSTEM_ORG_ID, None, Vec::new())
    }

    fn encode(fields: &[(&str, &str)]) -> String {
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish()
    }

    fn body(action: &str, fields: &[(&str, &str)]) -> Bytes {
        format!("action={action}&{}", encode(fields)).into()
    }

    #[tokio::test]
    async fn bulk_issue_actions_match_the_list_for_environment_and_tag() {
        let f = Fixture::new().await;
        let issues = [
            ("prod-firefox", "production", "firefox"),
            ("staging-chrome", "staging", "chrome"),
            ("staging-firefox", "staging", "firefox"),
        ];
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);
        let filters: [Case; 3] = [
            (
                &[("environment", "staging")],
                &["staging-chrome", "staging-firefox"],
            ),
            (
                &[("tag", "browser=firefox")],
                &["prod-firefox", "staging-firefox"],
            ),
            (
                &[("environment", "staging"), ("tag", "browser=firefox")],
                &["staging-firefox"],
            ),
        ];

        for (fields, expected) in filters {
            for action in ["delete", "resolve", "ignore"] {
                for table in ["issue_tag_values", "issues"] {
                    sqlx::query(crate::db::dyn_sql(&format!("DELETE FROM {table}")))
                        .execute(f.pool())
                        .await
                        .unwrap();
                }
                for (fp, environment, browser) in issues {
                    insert_test_issue(
                        f.pool(),
                        fp,
                        10,
                        Some("boom"),
                        Some("error"),
                        100,
                        100,
                        1,
                        "unresolved",
                    )
                    .await;
                    for (key, value) in [("environment", environment), ("browser", browser)] {
                        sqlx::query(sql!(
                            "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count)
                             VALUES (10, ?1, ?2, ?3, 1)"
                        ))
                        .bind(fp)
                        .bind(key)
                        .bind(value)
                        .execute(f.pool())
                        .await
                        .unwrap();
                    }
                }

                let uri = format!("/?{}", encode(fields)).parse().unwrap();
                let params = axum::extract::Query::<ListParams>::try_from_uri(&uri).unwrap();
                let filter = issue_filter_from_params(&params, "event");
                let page = Page::new(None, None);
                let list = queries::issues::list_issues(f.pool(), 10, &filter, &page, None)
                    .await
                    .unwrap();
                let mut listed: Vec<String> =
                    list.items.into_iter().map(|i| i.fingerprint).collect();
                listed.sort();
                assert_eq!(listed, expected);

                let mut form = vec![("mode", "all_matching")];
                form.extend_from_slice(fields);
                let resp = issues_bulk(
                    State(f.state.clone()),
                    superuser(),
                    ProjectPath(10),
                    body(action, &form),
                )
                .await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER);

                let untouched = f
                    .sorted("SELECT fingerprint FROM issues WHERE status = 'unresolved'")
                    .await;
                let unlisted: Vec<&str> = issues
                    .iter()
                    .map(|(fp, ..)| *fp)
                    .filter(|fp| !expected.contains(fp))
                    .collect();
                assert_eq!(untouched, unlisted, "{action} with {fields:?}");
            }
        }
    }

    #[tokio::test]
    async fn events_bulk_with_a_project_filter_stays_in_the_project() {
        let f = Fixture::new().await;
        let mut left = Vec::new();
        for active in [f.owner(), superuser()] {
            f.reset_events().await;
            let form = [
                ("mode", "all_matching"),
                ("level", "error"),
                ("project_id", "10"),
            ];
            assert_eq!(f.events_bulk(active, &form).await, StatusCode::SEE_OTHER);
            left.push(f.events().await);
        }
        let expected = ["a11", "b20", "c30", "s40"];
        assert_eq!(left, [expected, expected], "owner, superuser");
    }

    #[tokio::test]
    async fn events_bulk_selected_ids_stay_in_the_posted_project() {
        let f = Fixture::new().await;
        let mut outcomes = Vec::new();
        for active in [f.owner(), superuser()] {
            f.reset_events().await;
            let form = [
                ("mode", "selected"),
                ("project_id", "10"),
                ("ids", "a10"),
                ("ids", "b20"),
            ];
            let status = f.events_bulk(active, &form).await;
            outcomes.push((status, f.events().await.len()));
        }
        let refused = (StatusCode::FORBIDDEN, ALL_EVENTS.len());
        assert_eq!(outcomes, [refused, refused], "owner, superuser");

        let form = [("mode", "selected"), ("project_id", "10"), ("ids", "a10")];
        let status = f.events_bulk(f.owner(), &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(f.events().await, ["a11", "b20", "c30", "s40"]);
    }

    #[tokio::test]
    async fn events_bulk_refuses_an_unparsable_project_id() {
        let f = Fixture::new().await;
        for project_id in ["abc", "10x", "-1"] {
            for target in [("mode", "all_matching"), ("ids", "a10")] {
                let form = [
                    ("mode", "selected"),
                    target,
                    ("level", "error"),
                    ("project_id", project_id),
                ];
                let status = f.events_bulk(superuser(), &form).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{project_id}");
            }
        }
        assert_eq!(f.events().await, ALL_EVENTS);

        let form = [("mode", "selected"), ("project_id", " "), ("ids", "a10")];
        let status = f.events_bulk(superuser(), &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "blank means no project");
        assert_eq!(f.events().await, ["a11", "b20", "c30", "s40"]);
    }

    #[tokio::test]
    async fn events_bulk_covers_every_owned_org() {
        let f = Fixture::new().await;
        let form = [("mode", "all_matching"), ("level", "error")];
        let status = f.events_bulk(f.owner(), &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(f.events().await, ["c30", "s40"]);

        f.reset_events().await;
        let form = [
            ("mode", "selected"),
            ("ids", "a10"),
            ("ids", "b20"),
            ("ids", "already-gone"),
        ];
        let status = f.events_bulk(f.owner(), &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(f.events().await, ["a11", "c30", "s40"]);
    }

    #[tokio::test]
    async fn events_bulk_refuses_a_selection_outside_owned_orgs() {
        let f = Fixture::new().await;
        for foreign in ["c30", "s40"] {
            let form = [("mode", "selected"), ("ids", "a10"), ("ids", foreign)];
            let status = f.events_bulk(f.owner(), &form).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{foreign}");
            assert_eq!(f.events().await, ALL_EVENTS);
        }
    }

    #[tokio::test]
    async fn events_bulk_without_an_owned_org_is_403() {
        let f = Fixture::new().await;
        let member = ActiveOrg::with_memberships(
            f.org_c,
            Some(Role::Member),
            vec![(f.org_c, Role::Member), (SYSTEM_ORG_ID, Role::Owner)],
        );
        let forms: [&[(&str, &str)]; 3] = [
            &[("mode", "all_matching"), ("level", "error")],
            &[("mode", "selected"), ("ids", "c30")],
            &[("mode", "selected"), ("project_id", "30"), ("ids", "c30")],
        ];
        for form in forms {
            let status = f.events_bulk(member.clone(), form).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{form:?}");
        }
        assert_eq!(f.events().await, ALL_EVENTS);
    }

    #[tokio::test]
    async fn events_bulk_refuses_an_unfiltered_instance_delete() {
        let f = Fixture::new().await;
        for field in [("level", ""), ("trace", " "), ("period", "24h")] {
            let form = [("mode", "all_matching"), field];
            let status = f.events_bulk(superuser(), &form).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field:?}");
        }
        assert_eq!(f.events().await, ALL_EVENTS);
    }

    #[tokio::test]
    async fn monitor_bulk_deletes_only_its_slug() {
        let f = Fixture::new().await;
        for (id, project_id, item_type, slug) in [
            ("nightly", 10, ItemType::CheckIn, "nightly"),
            ("nightly-event", 10, ItemType::Event, "nightly"),
            ("hourly", 10, ItemType::CheckIn, "hourly"),
            ("other-project", 11, ItemType::CheckIn, "nightly"),
        ] {
            insert_typed_event(f.pool(), id, project_id, item_type, 100, 100, None).await;
            sqlx::query(sql!(
                "UPDATE events SET monitor_slug = ?1 WHERE event_id = ?2"
            ))
            .bind(slug)
            .bind(id)
            .execute(f.pool())
            .await
            .unwrap();
        }

        let resp = monitor_checkins_bulk(
            State(f.state.clone()),
            f.owner(),
            Path((10, "nightly".into())),
            body("delete", &[("mode", "all_matching")]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let left = f
            .sorted("SELECT event_id FROM events WHERE monitor_slug IS NOT NULL")
            .await;
        assert_eq!(left, ["hourly", "other-project"]);
        assert!(f.events().await.contains(&"a10".to_string()));
    }

    #[tokio::test]
    async fn monitor_bulk_redirect_encodes_the_slug() {
        let f = Fixture::new().await;
        for (slug, encoded) in [
            ("nightly-backup", "nightly-backup"),
            ("backup/db #1?", "backup%2Fdb%20%231%3F"),
        ] {
            let resp = monitor_checkins_bulk(
                State(f.state.clone()),
                f.owner(),
                Path((10, slug.into())),
                body("delete", &[("mode", "all_matching")]),
            )
            .await;
            let location = resp.headers()["location"].to_str().unwrap();
            let path = location.split('?').next().unwrap();
            assert_eq!(path, format!("/web/projects/10/monitors/{encoded}/"));
        }
    }

    #[tokio::test]
    async fn trace_filter_is_normalised_like_the_list() {
        let f = Fixture::new().await;
        for trace in [" AABBCCDDEEFF00112233445566778899 ", "AABBCCDD"] {
            f.reset_events().await;
            sqlx::query(
                "UPDATE events SET trace_id = 'aabbccddeeff00112233445566778899' WHERE event_id = 'a10'",
            )
            .execute(f.pool())
            .await
            .unwrap();
            let form = [("mode", "all_matching"), ("trace", trace)];
            let status = f.events_bulk(f.owner(), &form).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert_eq!(f.events().await, ["a11", "b20", "c30", "s40"], "{trace}");
        }
    }

    /// Holds up every delete until the returned sender fires.
    async fn block_deletes() -> oneshot::Sender<()> {
        let (held_tx, held) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        tokio::spawn(run_to_completion(async move {
            let _ = held_tx.send(());
            let _ = released.await;
            Ok(())
        }));
        held.await.unwrap();
        release
    }

    /// Stores a fatal event in project 10, received at the database's current time.
    async fn receive_event(pool: &DbPool, id: &str, fingerprint: &str) {
        sqlx::query(sql!(
            "INSERT INTO events (event_id, item_type, project_id, public_key, timestamp, level, fingerprint)
             VALUES (?1, 'event', 10, 'testkey', 100, 'fatal', ?2)"
        ))
        .bind(id)
        .bind(fingerprint)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn filter_delete_stops_at_the_click() {
        let mut outcomes = Vec::new();
        for by_issue in [false, true] {
            let f = Fixture::new().await;
            insert_test_issue(f.pool(), "fp", 10, None, None, 100, 100, 1, "unresolved").await;
            receive_event(f.pool(), "before", "fp").await;

            let release = block_deletes().await;
            let state = f.state.clone();
            let request = tokio::spawn(async move {
                if by_issue {
                    let form = body("delete", &[("mode", "all_matching")]);
                    issues_bulk(State(state), superuser(), ProjectPath(10), form).await
                } else {
                    let form = body("delete", &[("mode", "all_matching"), ("level", "fatal")]);
                    events_bulk(State(state), superuser(), form).await
                }
            });
            tokio::time::sleep(Duration::from_secs(2)).await;

            receive_event(f.pool(), "after", "fp").await;
            receive_event(f.pool(), "new", "fp-new").await;
            insert_test_issue(
                f.pool(),
                "fp-new",
                10,
                None,
                None,
                100,
                100,
                1,
                "unresolved",
            )
            .await;
            sqlx::query(sql!(
                "UPDATE issues SET user_hll = ?1 WHERE fingerprint = 'fp-new'"
            ))
            .bind(vec![1u8])
            .execute(f.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO issue_tag_values (project_id, fingerprint, tag_key, tag_value, count)
                 VALUES (10, 'fp-new', 'browser', 'firefox', 1)",
            )
            .execute(f.pool())
            .await
            .unwrap();

            release.send(()).unwrap();
            assert_eq!(request.await.unwrap().status(), StatusCode::SEE_OTHER);

            let events = f
                .sorted("SELECT event_id FROM events WHERE level = 'fatal'")
                .await;
            let users: Option<Vec<u8>> =
                sqlx::query_scalar("SELECT user_hll FROM issues WHERE fingerprint = 'fp-new'")
                    .fetch_optional(f.pool())
                    .await
                    .unwrap()
                    .flatten();
            let tags = count_rows(f.pool(), "issue_tag_values").await;
            outcomes.push((events, users, tags));
        }
        let expected = (vec!["after".into(), "new".into()], Some(vec![1u8]), 1);
        assert_eq!(outcomes, [expected.clone(), expected], "events, issues");
    }

    #[tokio::test]
    async fn dropped_request_still_finishes_the_delete() {
        let f = Fixture::new().await;
        for (id, level) in [("gone", "fatal"), ("kept", "error")] {
            insert_test_event(f.pool(), id, 10, 100, Some("fp"), Some(level), None).await;
        }
        insert_test_issue(f.pool(), "fp", 10, None, None, 100, 100, 2, "unresolved").await;

        let release = block_deletes().await;
        let state = f.state.clone();
        let request = tokio::spawn(async move {
            let form = [("mode", "all_matching"), ("level", "fatal")];
            events_bulk(State(state), superuser(), body("delete", &form)).await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(f.events().await.contains(&"gone".to_string()));
        release.send(()).unwrap();

        let issue_count = async {
            loop {
                let count: i64 = sqlx::query_scalar("SELECT event_count FROM issues")
                    .fetch_one(f.pool())
                    .await
                    .unwrap();
                if count == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), issue_count)
            .await
            .expect("the delete runs on and recounts the issue");
        assert!(!f.events().await.contains(&"gone".to_string()));
    }
}
