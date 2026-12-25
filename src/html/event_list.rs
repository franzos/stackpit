use askama::Template;
use axum::extract::{Query, RawQuery, State};
use axum::response::IntoResponse;

use crate::extractors::{BrowserDefaults, ReadPool};
use crate::html::chrome::PageChrome;
use crate::html::render_template;
use crate::html::utils::{
    build_filter_qs, cross_org_scope, defaults_redirect_url, event_filter_from_params, Chrome,
    CrossOrgScope, ListParams,
};
use crate::orgs::extractor::ActiveOrg;
use crate::queries;
use crate::queries::types::PagedResult;
use crate::server::AppState;

use super::HtmlError;

#[allow(unused_imports)]
use crate::html::filters;

#[derive(Template)]
#[template(path = "event_list.html")]
struct EventListTemplate {
    result: PagedResult<queries::EventSummary>,
    query: String,
    level: String,
    project_id: String,
    item_type: String,
    trace: String,
    sort: String,
    filter_qs: String,
    base_qs: String,
    chrome: PageChrome,
}

pub async fn handler(
    BrowserDefaults(defaults): BrowserDefaults,
    RawQuery(raw_qs): RawQuery,
    State(_state): State<AppState>,
    ReadPool(pool): ReadPool,
    Chrome(chrome): Chrome,
    Query(mut params): Query<ListParams>,
    active: ActiveOrg,
) -> Result<axum::response::Response, HtmlError> {
    if let Some(url) = defaults_redirect_url(
        "/web/events/",
        raw_qs.as_deref(),
        &defaults,
        &["level", "item_type"],
    ) {
        return Ok(axum::response::Redirect::to(&url).into_response());
    }
    // A fresh visit (no type in the query at all) defaults to error events so
    // the far more numerous session/transaction pings don't bury them.
    // Choosing "All types" submits item_type="" and is respected as-is.
    if params.item_type.is_none() {
        params.item_type = Some("event".to_string());
    }
    let query_str = params.query.clone().unwrap_or_default();
    let level_str = params.level.clone().unwrap_or_default();
    let project_id_str = params.project_id.map(|p| p.to_string()).unwrap_or_default();
    let item_type_str = params.item_type.clone().unwrap_or_default();
    let trace_str = params.trace.clone().unwrap_or_default();
    let sort_str = params.sort.clone().unwrap_or_default();

    let filter = event_filter_from_params(&params);
    let page = params.page.page();
    // Same rule as the release list: when narrowed to a project the caller can reach,
    // scope to that project's org so a project in another of the caller's orgs is not
    // silently shown as empty.
    let project_scope = match params.project_id {
        Some(pid) => crate::orgs::extractor::require_project_scope(&active, &pool, pid as i64)
            .await
            .ok(),
        None => None,
    };
    let scope = cross_org_scope(&active, project_scope.as_ref());

    // A pasted trace id is a lookup, so hand over the waterfall rather than the
    // rows behind it. Missing the trace falls through to the ordinary search.
    if let Some(needle) = queries::trace_id_candidate(&query_str) {
        let org_ids = scope.org_ids();
        // Unfiltered on purpose: `resolve_trace_id` returns `MIN(project_id)`,
        // so pre-filtering on it would pin the page to an arbitrary hop and hide
        // the rest of the trace — the opposite of what a pasted id asks for.
        if let Some((_, trace_id)) =
            queries::events::resolve_trace_id(&pool, &needle, params.project_id, org_ids.as_deref())
                .await?
        {
            return Ok(
                axum::response::Redirect::to(&format!("/web/traces/{trace_id}/")).into_response(),
            );
        }
    }

    // Unscoped, this used to fall back to the session's own org, which owns no
    // projects for a user sitting in their personal org — so the whole cross-project
    // view rendered empty.
    let result = match scope {
        CrossOrgScope::All => queries::events::list_all_events(&pool, &filter, &page, None).await?,
        CrossOrgScope::Project(org_id) => {
            queries::events::list_all_events(&pool, &filter, &page, Some(org_id)).await?
        }
        CrossOrgScope::Memberships(org_ids) => {
            queries::events::list_all_events_for_orgs(&pool, &filter, &page, org_ids).await?
        }
    };

    let (base_qs, filter_qs) = build_filter_qs(
        &[
            ("query", &query_str),
            ("level", &level_str),
            ("project_id", &project_id_str),
            ("item_type", &item_type_str),
            ("trace", &trace_str),
        ],
        &sort_str,
    );

    let tmpl = EventListTemplate {
        result,
        query: query_str,
        level: level_str,
        project_id: project_id_str,
        item_type: item_type_str,
        trace: trace_str,
        sort: sort_str,
        filter_qs,
        base_qs,
        chrome,
    };

    Ok(render_template(&tmpl))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::LanguageIdentifier;
    use unic_langid::langid;

    fn empty_template(locale: LanguageIdentifier) -> EventListTemplate {
        EventListTemplate {
            result: PagedResult {
                items: Vec::<queries::EventSummary>::new(),
                total: 0,
                offset: 0,
                limit: 25,
                total_capped: false,
            },
            query: String::new(),
            level: String::new(),
            project_id: String::new(),
            item_type: String::new(),
            trace: String::new(),
            sort: String::new(),
            filter_qs: String::new(),
            base_qs: String::new(),
            chrome: PageChrome::new(String::new(), locale, "/web/projects/".into()),
        }
    }

    fn summary(event_id: &str, trace_id: Option<&str>) -> queries::EventSummary {
        queries::EventSummary {
            event_id: event_id.into(),
            item_type: crate::ingest::models::ItemType::Event,
            project_id: 7,
            project_name: None,
            fingerprint: None,
            timestamp: 1_700_000_000,
            level: Some("error".into()),
            title: Some("boom".into()),
            platform: None,
            release: None,
            environment: None,
            trace_id: trace_id.map(String::from),
        }
    }

    #[test]
    fn a_traced_row_links_to_the_trace_page_and_an_untraced_one_does_not() {
        let trace = "aabbccddeeff00112233445566778899";
        let mut tmpl = empty_template(langid!("en"));
        tmpl.result.items = vec![summary("e1", Some(trace)), summary("e2", None)];
        tmpl.result.total = 2;
        let out = tmpl.render().expect("render");

        assert_eq!(
            out.matches(&format!("href=\"/web/traces/{trace}/\""))
                .count(),
            1,
            "the traced row links to the org trace page"
        );
        // Two rows, two trace cells, plus the sidebar's own `/web/traces/`
        // entry: only one of the rows carries a link.
        assert_eq!(out.matches("href=\"/web/traces/").count(), 2);
    }

    #[test]
    fn a_replay_row_links_to_the_replay_page() {
        use crate::ingest::models::ItemType;

        let mut tmpl = empty_template(langid!("en"));
        tmpl.result.items = [
            ("e1", ItemType::Event),
            ("r1", ItemType::ReplayRecording),
            ("r2", ItemType::ReplayVideo),
        ]
        .map(|(event_id, item_type)| queries::EventSummary {
            item_type,
            ..summary(event_id, None)
        })
        .into();
        tmpl.result.total = 3;
        let out = tmpl.render().expect("render");

        for path in ["events/e1", "replays/r1", "replays/r2"] {
            assert!(
                out.contains(&format!("href=\"/web/projects/7/{path}/\"")),
                "{path}: {out}"
            );
        }
    }

    #[test]
    fn event_list_posts_the_project_filter() {
        let hidden = r#"<input type="hidden" name="project_id""#;
        let mut tmpl = empty_template(langid!("en"));
        tmpl.result.items = vec![summary("e1", None)];
        tmpl.result.total = 1;
        assert!(!tmpl.render().expect("render").contains(hidden));

        tmpl.project_id = "7".into();
        let out = tmpl.render().expect("render");
        assert_eq!(
            out.matches(&format!(r#"{hidden} value="7">"#)).count(),
            2,
            "the all-matching and the selected form both post it"
        );
    }

    // Empty-collection render must not leak an unresolved Fluent key in either locale.
    #[test]
    fn renders_without_missing_keys() {
        for lang in [langid!("en"), langid!("de")] {
            let out = empty_template(lang.clone()).render().expect("render");
            assert!(
                !out.contains(crate::i18n::MISSING_PREFIX),
                "missing localization key for {lang} in event_list render"
            );
        }
    }

    // The empty render skips the count-bearing pagination, so exercise those keys directly.
    #[test]
    fn counted_keys_resolve() {
        for lang in [langid!("en"), langid!("de")] {
            let chrome = PageChrome::new(String::new(), lang.clone(), "/web/projects/".into());
            for (id, n) in [
                ("events-count", 1),
                ("events-count", 5),
                ("events-bulk-delete-all", 3),
                ("events-bulk-delete-all-confirm", 3),
            ] {
                let s = chrome.tv_count(id, n);
                assert!(
                    !s.contains(crate::i18n::MISSING_PREFIX),
                    "missing {id} for {lang}"
                );
            }
        }
    }
}
