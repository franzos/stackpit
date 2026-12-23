use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;

use crate::extractors::ProjectPath;
use crate::filter::admin;
use crate::html::chrome::PageChrome;
use crate::html::flash::Flash;
use crate::html::render_template;
use crate::html::utils::Chrome;
use crate::orgs::extractor::{require_project_owner, require_project_scope, ActiveOrg};
use crate::queries;
use crate::server::AppState;

use super::HtmlError;

/// Runs a filter write, reloads the engine on success, then renders.
async fn write_then_render(
    state: &AppState,
    project_id: u64,
    chrome: &PageChrome,
    result: anyhow::Result<()>,
    success_msg: &str,
) -> axum::response::Response {
    match admin::persist_and_reload(&state.writer_pool, &state.filter_engine, result).await {
        Ok(()) => {
            render_filters(
                state,
                project_id,
                Some(Flash::ok(success_msg.into())),
                chrome,
            )
            .await
        }
        Err(e) => render_filters(state, project_id, Some(chrome.flash_err(e)), chrome).await,
    }
}

/// Like `write_then_render`, but the query reports rows affected so a zero
/// count surfaces as a not-found message instead of a spurious success.
async fn delete_then_render(
    state: &AppState,
    project_id: u64,
    chrome: &PageChrome,
    result: anyhow::Result<u64>,
    label: &str,
    success_msg: &str,
) -> axum::response::Response {
    match result {
        Ok(0) => {
            render_filters_status(
                state,
                project_id,
                Some(Flash::err(format!(
                    "{} {}",
                    chrome.t("common-error-prefix"),
                    chrome.tv1("flash-not-found-filter", "label", label)
                ))),
                chrome,
                StatusCode::NOT_FOUND,
            )
            .await
        }
        Ok(_) => {
            admin::reload(&state.writer_pool, &state.filter_engine).await;
            render_filters(
                state,
                project_id,
                Some(Flash::ok(success_msg.into())),
                chrome,
            )
            .await
        }
        Err(e) => render_filters(state, project_id, Some(chrome.flash_err(e)), chrome).await,
    }
}

/// Every reload and start loads the filter text of all projects.
const MAX_FILTER_CHARS: usize = 1000;
const FILTER_TOO_LONG: &str = "Filter text is limited to 1,000 characters.";

fn too_long(value: &str) -> bool {
    value.chars().count() > MAX_FILTER_CHARS
}

/// Trims `value`, returning it when non-empty and short enough, otherwise an
/// error response as a 422 on the filters page (`msg` when empty).
#[allow(clippy::result_large_err)]
async fn require_nonempty(
    value: &str,
    msg: &str,
    state: &AppState,
    project_id: u64,
    chrome: &PageChrome,
) -> Result<String, axum::response::Response> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(validation_error(state, project_id, msg, chrome).await)
    } else if too_long(trimmed) {
        Err(validation_error(state, project_id, FILTER_TOO_LONG, chrome).await)
    } else {
        Ok(trimmed.to_string())
    }
}

#[derive(Template)]
#[template(path = "project_settings_filters.html")]
struct ProjectFiltersTemplate {
    project_id: u64,
    nav: crate::queries::ProjectNavCounts,
    message: Option<Flash>,
    browser_extensions_enabled: bool,
    localhost_enabled: bool,
    message_filters: Vec<(i64, String)>,
    rate_limit: u32,
    environment_filters: Vec<(i64, String)>,
    release_filters: Vec<(i64, String)>,
    ua_filters: Vec<(i64, String)>,
    filter_rules: Vec<queries::RawFilterRule>,
    ip_blocks: Vec<(i64, String)>,
    discard_stats: Vec<(String, String, u64)>,
    chrome: PageChrome,
}

pub async fn handler(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
) -> axum::response::Response {
    if let Err(r) = require_project_scope(&active, &state.pool, project_id as i64).await {
        return r;
    }
    render_filters(&state, project_id, None, &chrome).await
}

async fn render_filters(
    state: &AppState,
    project_id: u64,
    message: Option<Flash>,
    chrome: &PageChrome,
) -> axum::response::Response {
    render_filters_status(state, project_id, message, chrome, StatusCode::OK).await
}

async fn render_filters_status(
    state: &AppState,
    project_id: u64,
    message: Option<Flash>,
    chrome: &PageChrome,
    status: StatusCode,
) -> axum::response::Response {
    match build_filters_template(state, project_id, message, chrome).await {
        Ok(tmpl) => (status, render_template(&tmpl)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn validation_error(
    state: &AppState,
    project_id: u64,
    msg: &str,
    chrome: &PageChrome,
) -> axum::response::Response {
    render_filters_status(
        state,
        project_id,
        Some(Flash::err(msg.into())),
        chrome,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await
}

async fn build_filters_template(
    state: &AppState,
    project_id: u64,
    message: Option<Flash>,
    chrome: &PageChrome,
) -> Result<ProjectFiltersTemplate, HtmlError> {
    let inbound = queries::filters::get_inbound_filters(&state.pool, project_id).await?;
    let browser_extensions_enabled = inbound.contains("browser_extensions");
    let localhost_enabled = inbound.contains("localhost");

    let message_filters = queries::filters::list_message_filters(&state.pool, project_id).await?;
    let rate_limit = queries::filters::get_rate_limit(&state.pool, project_id).await?;
    let environment_filters =
        queries::filters::list_environment_filters(&state.pool, project_id).await?;
    let release_filters = queries::filters::list_release_filters(&state.pool, project_id).await?;
    let ua_filters = queries::filters::list_user_agent_filters(&state.pool, project_id).await?;
    let filter_rules = queries::filters::list_filter_rules(&state.pool, project_id).await?;
    let ip_blocks = queries::filters::list_ip_blocks(&state.pool, project_id).await?;
    let discard_stats = queries::filters::list_discard_stats(&state.pool, project_id).await?;

    let nav = state.nav_counts(project_id).await;

    Ok(ProjectFiltersTemplate {
        project_id,
        nav,
        message,
        browser_extensions_enabled,
        localhost_enabled,
        message_filters,
        rate_limit,
        environment_filters,
        release_filters,
        ua_filters,
        filter_rules,
        ip_blocks,
        discard_stats,
        chrome: chrome.clone(),
    })
}

#[derive(Deserialize)]
pub struct InboundFilterForm {
    #[serde(default)]
    pub browser_extensions: Option<String>,
    #[serde(default)]
    pub localhost: Option<String>,
}

#[derive(Deserialize)]
pub struct PatternForm {
    pub pattern: String,
}

#[derive(Deserialize)]
pub struct EnvironmentForm {
    pub environment: String,
}

#[derive(Deserialize)]
pub struct RateLimitForm {
    pub max_events_per_minute: u32,
}

#[derive(Deserialize)]
pub struct CidrForm {
    pub cidr: String,
}

#[derive(Deserialize)]
pub struct RuleForm {
    pub field: String,
    pub operator: String,
    pub value: String,
    pub action: String,
    pub sample_rate: Option<f64>,
    #[serde(default)]
    pub priority: i32,
}

pub async fn set_inbound_filters(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<InboundFilterForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let browser = form.browser_extensions.is_some();
    let localhost = form.localhost.is_some();

    for (filter_id, enabled) in [("browser_extensions", browser), ("localhost", localhost)] {
        if let Err(e) =
            queries::filters::set_inbound_filter(&state.writer_pool, project_id, filter_id, enabled)
                .await
        {
            return render_filters(&state, project_id, Some(chrome.flash_err(e)), &chrome).await;
        }
    }
    admin::reload(&state.writer_pool, &state.filter_engine).await;

    render_filters(
        &state,
        project_id,
        Some(Flash::ok(chrome.t("flash-inbound-filters-updated"))),
        &chrome,
    )
    .await
}

pub async fn add_message_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<PatternForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let pattern = match require_nonempty(
        &form.pattern,
        &chrome.t("flash-pattern-required"),
        &state,
        project_id,
        &chrome,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let result =
        queries::filters::create_message_filter(&state.writer_pool, project_id, &pattern).await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-message-filter-added"),
    )
    .await
}

pub async fn delete_message_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result = queries::filters::delete_message_filter(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("projects-filter-label-message"),
        &chrome.t("flash-message-filter-removed"),
    )
    .await
}

pub async fn set_rate_limit(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<RateLimitForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result = queries::filters::set_rate_limit(
        &state.writer_pool,
        project_id,
        None,
        form.max_events_per_minute,
    )
    .await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-rate-limit-updated"),
    )
    .await
}

pub async fn add_environment_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<EnvironmentForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let env = match require_nonempty(
        &form.environment,
        &chrome.t("flash-environment-required"),
        &state,
        project_id,
        &chrome,
    )
    .await
    {
        Ok(e) => e,
        Err(resp) => return resp,
    };
    let result =
        queries::filters::add_environment_filter(&state.writer_pool, project_id, &env).await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-environment-excluded"),
    )
    .await
}

pub async fn delete_environment_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result =
        queries::filters::delete_environment_filter(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("projects-filter-label-environment"),
        &chrome.t("flash-environment-filter-removed"),
    )
    .await
}

pub async fn add_release_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<PatternForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let pattern = match require_nonempty(
        &form.pattern,
        &chrome.t("flash-pattern-required"),
        &state,
        project_id,
        &chrome,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let result =
        queries::filters::add_release_filter(&state.writer_pool, project_id, &pattern).await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-release-filter-added"),
    )
    .await
}

pub async fn delete_release_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result = queries::filters::delete_release_filter(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("projects-filter-label-release"),
        &chrome.t("flash-release-filter-removed"),
    )
    .await
}

pub async fn add_ua_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<PatternForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let pattern = match require_nonempty(
        &form.pattern,
        &chrome.t("flash-pattern-required"),
        &state,
        project_id,
        &chrome,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let result =
        queries::filters::add_user_agent_filter(&state.writer_pool, project_id, &pattern).await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-ua-filter-added"),
    )
    .await
}

pub async fn delete_ua_filter(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result =
        queries::filters::delete_user_agent_filter(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("projects-filter-label-user-agent"),
        &chrome.t("flash-ua-filter-removed"),
    )
    .await
}

pub async fn add_filter_rule(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<RuleForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    use crate::filter::rules::{FilterAction, FilterField, FilterOperator};

    if too_long(&form.field) || too_long(&form.value) {
        return validation_error(&state, project_id, FILTER_TOO_LONG, &chrome).await;
    }
    if !FilterField::is_valid(&form.field) {
        return validation_error(
            &state,
            project_id,
            &chrome.tv1("flash-unrecognized-field", "value", &form.field),
            &chrome,
        )
        .await;
    }
    if !FilterOperator::is_valid(&form.operator) {
        return validation_error(
            &state,
            project_id,
            &chrome.tv1("flash-unrecognized-operator", "value", &form.operator),
            &chrome,
        )
        .await;
    }
    if !FilterAction::is_valid(&form.action) {
        return validation_error(
            &state,
            project_id,
            &chrome.tv1("flash-unrecognized-action", "value", &form.action),
            &chrome,
        )
        .await;
    }

    let result = queries::filters::create_filter_rule(
        &state.writer_pool,
        project_id,
        &form.field,
        &form.operator,
        &form.value,
        &form.action,
        form.sample_rate,
        form.priority,
    )
    .await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-rule-added"),
    )
    .await
}

pub async fn delete_filter_rule(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result = queries::filters::delete_filter_rule(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("projects-filter-label-rule"),
        &chrome.t("flash-rule-removed"),
    )
    .await
}

pub async fn add_ip_block(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    ProjectPath(project_id): ProjectPath,
    Form(form): Form<CidrForm>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let cidr = match require_nonempty(
        &form.cidr,
        &chrome.t("flash-cidr-required"),
        &state,
        project_id,
        &chrome,
    )
    .await
    {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if crate::filter::cidr::CidrBlock::parse(&cidr).is_none() {
        return validation_error(&state, project_id, &chrome.t("flash-invalid-cidr"), &chrome)
            .await;
    }
    let result = queries::filters::add_ip_block(&state.writer_pool, project_id, &cidr).await;
    write_then_render(
        &state,
        project_id,
        &chrome,
        result,
        &chrome.t("flash-ip-block-added"),
    )
    .await
}

pub async fn delete_ip_block(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
    Path((project_id, id)): Path<(u64, i64)>,
) -> axum::response::Response {
    if let Err(r) = require_project_owner(&active, &state.pool, project_id as i64).await {
        return r;
    }
    let result = queries::filters::delete_ip_block(&state.writer_pool, id, project_id).await;
    delete_then_render(
        &state,
        project_id,
        &chrome,
        result,
        "IP block",
        &chrome.t("flash-ip-block-removed"),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;

    const PROJECT: u64 = 7;

    async fn state() -> AppState {
        let pool = crate::db::open_test_pool().await;
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, name, org_id) VALUES (?1, 'demo', 1)"
        ))
        .bind(PROJECT as i64)
        .execute(&pool)
        .await
        .unwrap();
        AppState::for_test(pool).0
    }

    fn superuser() -> ActiveOrg {
        ActiveOrg::with_memberships(1, None, Vec::new())
    }

    fn chrome() -> Chrome {
        Chrome(PageChrome::new(
            "csrf".into(),
            unic_langid::langid!("en"),
            "/web/projects/".into(),
        ))
    }

    async fn status_and_body(resp: axum::response::Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn rate_limit_above_i32_is_rejected() {
        let state = state().await;
        let submit = |max_events_per_minute| {
            set_rate_limit(
                State(state.clone()),
                superuser(),
                chrome(),
                ProjectPath(PROJECT),
                Form(RateLimitForm {
                    max_events_per_minute,
                }),
            )
        };
        let max = i32::MAX as u32;

        let (_, html) = status_and_body(submit(max + 1).await).await;
        assert!(html.contains("rate limit must be at most 2147483647"));
        let stored = queries::filters::get_rate_limit(&state.pool, PROJECT);
        assert_eq!(stored.await.unwrap(), 0);

        submit(max).await;
        let stored = queries::filters::get_rate_limit(&state.pool, PROJECT);
        assert_eq!(stored.await.unwrap(), max);
    }

    #[tokio::test]
    async fn filter_text_over_1000_chars_is_refused() {
        let state = state().await;
        let add_message = |pattern: String| {
            add_message_filter(
                State(state.clone()),
                superuser(),
                chrome(),
                ProjectPath(PROJECT),
                Form(PatternForm { pattern }),
            )
        };
        let add_rule = |field: String, value: String| {
            add_filter_rule(
                State(state.clone()),
                superuser(),
                chrome(),
                ProjectPath(PROJECT),
                Form(RuleForm {
                    field,
                    operator: "equals".into(),
                    value,
                    action: "drop".into(),
                    sample_rate: None,
                    priority: 0,
                }),
            )
        };
        // Two bytes per character: the limit counts characters.
        let text = |chars: usize| "\u{e9}".repeat(chars);
        let tag = |chars: usize| format!("tags.{}", text(chars - 5));

        for resp in [
            add_message(text(1001)).await,
            add_rule("title".into(), text(1001)).await,
            add_rule(tag(1001), "x".into()).await,
        ] {
            let (status, html) = status_and_body(resp).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(html.contains("limited to 1,000 characters"));
        }

        add_message(text(1000)).await;
        add_rule(tag(1000), text(1000)).await;
        let messages = queries::filters::list_message_filters(&state.pool, PROJECT);
        assert_eq!(messages.await.unwrap().len(), 1);
        let rules = queries::filters::list_filter_rules(&state.pool, PROJECT);
        assert_eq!(rules.await.unwrap().len(), 1);
    }
}
