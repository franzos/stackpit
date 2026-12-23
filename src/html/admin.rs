use askama::Template;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use serde::Deserialize;
use stackpit_auth::AuthContext;

use crate::html::chrome::PageChrome;
#[allow(unused_imports)]
use crate::html::filters;
use crate::html::utils::Chrome;
use crate::html::{render_template, HtmlError};
use crate::orgs::extractor::{require_superuser, ActiveOrg};
use crate::orgs::SYSTEM_ORG_ID;
use crate::queries::orgs::{list_non_system_orgs, OrgSummary};
use crate::queries::projects::{list_unassigned_projects, move_project_to_org, UnassignedProject};
use crate::queries::types::{PagedResult, Pagination};
use crate::queries::users::{clear_email, list_users, UserListItem};
use crate::server::AppState;

#[derive(Template)]
#[template(path = "admin_unassigned.html")]
struct UnassignedTemplate {
    projects: Vec<UnassignedProject>,
    orgs: Vec<OrgSummary>,
    chrome: PageChrome,
}

/// `GET /web/admin/unassigned`: superuser-only; lists projects still in the system org.
pub async fn unassigned_view(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
) -> Result<axum::response::Response, HtmlError> {
    if let Err(r) = require_superuser(&active) {
        return Ok(r);
    }
    let projects = list_unassigned_projects(&state.pool).await?;
    let orgs = list_non_system_orgs(&state.pool).await?;
    Ok(render_template(&UnassignedTemplate {
        projects,
        orgs,
        chrome,
    }))
}

#[derive(Deserialize)]
pub struct AssignForm {
    org_id: i64,
}

/// `POST /web/admin/projects/{id}/assign`: superuser-only; moves a project from the system org to the given org.
pub async fn assign_project(
    State(state): State<AppState>,
    active: ActiveOrg,
    Path(project_id): Path<i64>,
    Form(form): Form<AssignForm>,
) -> Result<axum::response::Response, HtmlError> {
    if let Err(r) = require_superuser(&active) {
        return Ok(r);
    }
    if !move_project_to_org(&state.writer_pool, project_id, SYSTEM_ORG_ID, form.org_id).await? {
        return Err(HtmlError(StatusCode::NOT_FOUND, "Project not found".into()));
    }
    Ok(Redirect::to("/web/admin/unassigned").into_response())
}

#[derive(Template)]
#[template(path = "admin_users.html")]
struct UsersTemplate {
    users: PagedResult<UserListItem>,
    chrome: PageChrome,
}

#[derive(Deserialize)]
pub struct UsersParams {
    #[serde(flatten)]
    page: Pagination,
}

/// `GET /web/admin/users`: superuser-only; lists OIDC users, newest first.
pub async fn users_view(
    State(state): State<AppState>,
    active: ActiveOrg,
    Query(params): Query<UsersParams>,
    Chrome(chrome): Chrome,
) -> Result<axum::response::Response, HtmlError> {
    if let Err(r) = require_superuser(&active) {
        return Ok(r);
    }
    let users = list_users(&state.pool, &params.page.page()).await?;
    Ok(render_template(&UsersTemplate { users, chrome }))
}

/// `POST /web/admin/users/{id}/clear-email`: superuser-only; drops a user's stored email.
pub async fn clear_user_email(
    State(state): State<AppState>,
    active: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Path(user_id): Path<i64>,
) -> Result<axum::response::Response, HtmlError> {
    if let Err(r) = require_superuser(&active) {
        return Ok(r);
    }
    if clear_email(&state.writer_pool, user_id).await? {
        let actor = opt_auth
            .as_ref()
            .map(|e| e.0.source())
            .map(|s| format!("{s:?}"))
            .unwrap_or_else(|| "unknown".to_owned());
        tracing::warn!(
            target: "stackpit::audit",
            actor = %actor,
            user_id,
            "user email cleared"
        );
    }
    Ok(Redirect::to("/web/admin/users").into_response())
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    // Pre-i18n-retrofit baseline: empty lists render the deterministic empty state.
    #[test]
    fn admin_unassigned_renders_stable() {
        let tmpl = UnassignedTemplate {
            projects: Vec::new(),
            orgs: Vec::new(),
            chrome: PageChrome::new(
                "test-csrf-token".into(),
                crate::locale::default_locale(),
                "/web/projects/".into(),
            ),
        };
        insta::assert_snapshot!(crate::html::redact_versions(tmpl.render().unwrap()));
    }

    // Populated render in en and de exercises the table-branch keys (columns,
    // id prefix, assign) that the empty-state snapshot does not reach.
    #[test]
    fn admin_unassigned_renders_populated_without_missing_keys() {
        use unic_langid::langid;
        for locale in [langid!("en"), langid!("de")] {
            let tmpl = UnassignedTemplate {
                projects: vec![UnassignedProject {
                    project_id: 7,
                    name: Some("Demo".into()),
                    source: Some("sdk".into()),
                }],
                orgs: vec![OrgSummary {
                    org_id: 2,
                    slug: "acme".into(),
                    name: Some("Acme".into()),
                }],
                chrome: PageChrome::new("csrf".into(), locale.clone(), "/web/projects/".into()),
            };
            let html = tmpl.render().expect("admin unassigned renders");
            assert!(
                !html.contains(crate::i18n::MISSING_PREFIX),
                "admin unassigned ({locale}) leaked a missing localization key: {html}"
            );
        }
    }

    #[test]
    fn admin_users_renders_stable() {
        let page = crate::queries::types::Page::new(None, None);
        let tmpl = UsersTemplate {
            users: PagedResult::from_page(Vec::new(), 0, &page),
            chrome: PageChrome::new(
                "test-csrf-token".into(),
                crate::locale::default_locale(),
                "/web/projects/".into(),
            ),
        };
        insta::assert_snapshot!(crate::html::redact_versions(tmpl.render().unwrap()));
    }

    #[test]
    fn admin_users_renders_populated_without_missing_keys() {
        use unic_langid::langid;
        let page = crate::queries::types::Page::new(None, None);
        for locale in [langid!("en"), langid!("de")] {
            let users = vec![
                UserListItem {
                    user_id: 2,
                    iss: "https://idp.test".into(),
                    sub: "alice".into(),
                    email: Some("alice@example.com".into()),
                    name: Some("Alice".into()),
                    last_seen: Some(1_700_000_000),
                },
                UserListItem {
                    user_id: 1,
                    iss: "https://idp.test".into(),
                    sub: "bob".into(),
                    email: None,
                    name: None,
                    last_seen: None,
                },
            ];
            let tmpl = UsersTemplate {
                users: PagedResult::from_page(users, 2, &page),
                chrome: PageChrome::new("csrf".into(), locale.clone(), "/web/projects/".into()),
            };
            let html = tmpl.render().expect("admin users renders");
            assert!(
                !html.contains(crate::i18n::MISSING_PREFIX),
                "admin users ({locale}) leaked a missing localization key: {html}"
            );
            assert_eq!(html.matches("/clear-email\"").count(), 1, "{html}");
        }
    }
}

#[cfg(test)]
mod router_tests {
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::{get, post};
    use axum::Router;
    use tower::ServiceExt;

    use crate::orgs::extractor::ActiveOrg;
    use crate::orgs::Role;
    use crate::queries::users;
    use crate::server::AppState;

    const ISS: &str = "https://idp.test";

    fn app(state: AppState, active: ActiveOrg) -> Router {
        Router::new()
            .route("/web/admin/users", get(super::users_view))
            .route(
                "/web/admin/users/{id}/clear-email",
                post(super::clear_user_email),
            )
            .route(
                "/web/admin/projects/{id}/assign",
                post(super::assign_project),
            )
            .layer(axum::middleware::from_fn(
                move |mut req: Request<Body>, next: axum::middleware::Next| {
                    req.extensions_mut().insert(active.clone());
                    next.run(req)
                },
            ))
            .with_state(state)
    }

    async fn email_of(pool: &crate::db::DbPool, sub: &str) -> Option<String> {
        users::find_by_iss_sub(pool, ISS, sub)
            .await
            .unwrap()
            .unwrap()
            .email
    }

    fn clear(user_id: i64) -> Request<Body> {
        Request::post(format!("/web/admin/users/{user_id}/clear-email"))
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn users_routes_forbid_org_members() {
        let pool = crate::db::open_test_pool().await;
        let user = users::upsert_from_oidc(&pool, ISS, "alice", Some("a@example.com"), None)
            .await
            .unwrap();
        let (state, _chans) = AppState::for_test(pool.clone());
        let app = app(state, ActiveOrg::bare(1, Some(Role::Member)));

        let list = app
            .clone()
            .oneshot(
                Request::get("/web/admin/users")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::FORBIDDEN);

        let post = app.oneshot(clear(user.user_id)).await.unwrap();
        assert_eq!(post.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            email_of(&pool, "alice").await.as_deref(),
            Some("a@example.com")
        );
    }

    #[tokio::test]
    async fn superuser_clears_email_and_returns_to_list() {
        let pool = crate::db::open_test_pool().await;
        let user = users::upsert_from_oidc(&pool, ISS, "alice", Some("a@example.com"), None)
            .await
            .unwrap();
        let (state, _chans) = AppState::for_test(pool.clone());
        let app = app(state, ActiveOrg::bare(1, None));

        let resp = app.oneshot(clear(user.user_id)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/web/admin/users");
        assert_eq!(email_of(&pool, "alice").await, None);
    }

    #[tokio::test]
    async fn assigning_moves_rules_digests_and_links() {
        use crate::orgs::SYSTEM_ORG_ID;
        use crate::queries::{projects, test_helpers};
        let pool = crate::db::open_test_pool().await;
        projects::upsert_synced_project(&pool, 510, "svc", SYSTEM_ORG_ID as u64)
            .await
            .unwrap();
        test_helpers::insert_alerting_rows(&pool, 510, SYSTEM_ORG_ID).await;
        let mut orgs = Vec::new();
        for slug in ["team", "other"] {
            let id = projects::upsert_organization(&pool, slug, None)
                .await
                .unwrap();
            orgs.push(id as i64);
        }
        let (state, _chans) = AppState::for_test(pool.clone());
        let app = app(state, ActiveOrg::bare(SYSTEM_ORG_ID, None));
        let assign = |org_id: i64| {
            app.clone().oneshot(
                Request::post("/web/admin/projects/510/assign")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("org_id={org_id}")))
                    .unwrap(),
            )
        };

        let team = orgs[0];
        assert_eq!(assign(team).await.unwrap().status(), StatusCode::SEE_OTHER);
        assert_eq!(
            test_helpers::alerting_rows(&pool, 510).await,
            (team, team, team, 0)
        );

        let again = assign(orgs[1]).await.unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            test_helpers::alerting_rows(&pool, 510).await,
            (team, team, team, 0)
        );
    }
}
