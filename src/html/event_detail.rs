use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;

use crate::domain::*;
use crate::extractors::ReadPool;
use crate::html::chrome::PageChrome;
use crate::html::render_template;
use crate::html::utils::Chrome;
use crate::orgs::extractor::ActiveOrg;
use crate::queries;
use crate::queries::types::{AttachmentInfo, EventNav};
use crate::queries::{event_supplements, ExtractedEventData};
use crate::server::AppState;

use super::{html_error, HtmlError};

#[allow(unused_imports)]
use crate::html::filters;

#[derive(Template)]
#[template(path = "event_detail.html")]
struct EventDetailTemplate {
    event: queries::EventDetail,
    nav: queries::ProjectNavCounts,
    summary_tags: Vec<SummaryTag>,
    exceptions: Vec<ExceptionData>,
    breadcrumbs: Vec<Breadcrumb>,
    tags: Vec<Tag>,
    contexts: Vec<ContextGroup>,
    request: Option<RequestInfo>,
    user: UserInfo,
    event_nav: EventNav,
    attachments: Vec<AttachmentInfo>,
    user_reports: Vec<queries::UserReportData>,
    own_feedback: Option<queries::types::UserFeedback>,
    measurements: Vec<Measurement>,
    raw_json: String,
    chrome: PageChrome,
}

pub async fn handler(
    active: ActiveOrg,
    State(state): State<AppState>,
    ReadPool(pool): ReadPool,
    Chrome(chrome): Chrome,
    Path((project_id, event_id)): Path<(u64, String)>,
) -> Result<axum::response::Response, HtmlError> {
    crate::orgs::extractor::require_project_scope(&active, &pool, project_id as i64)
        .await
        .map_err(|_| HtmlError(StatusCode::NOT_FOUND, "Not found".into()))?;
    let event = match queries::events::get_event_detail(&pool, &event_id).await? {
        Some(e) => e,
        None => return Err(HtmlError(StatusCode::NOT_FOUND, "Event not found".into())),
    };

    if event.project_id != project_id {
        return Err(HtmlError(
            StatusCode::NOT_FOUND,
            "Event not found in this project".into(),
        ));
    }

    let nav = state.nav_counts(project_id).await;

    let supplements = event_supplements::get_event_supplements(&pool, &event)
        .await
        .unwrap_or_default();

    let sourcemaps: std::collections::HashMap<String, ::sourcemap::SourceMap> =
        event_supplements::preload_sourcemaps(&pool, &event.payload, event.project_id).await;
    let resolver = move |debug_id: &str,
                         line: u32,
                         col: u32|
          -> Option<crate::ingest::sourcemap::ResolvedFrame> {
        let sm = sourcemaps.get(debug_id)?;
        crate::ingest::sourcemap::resolve_frame(sm, line, col)
    };

    let ExtractedEventData {
        summary_tags,
        exceptions,
        breadcrumbs,
        tags,
        contexts,
        request,
        user,
        event_nav,
        attachments,
        user_reports,
        own_feedback,
        measurements,
        raw_json,
    } = event_supplements::get_event_detail_data(&event, supplements, Some(&resolver));

    let tmpl = EventDetailTemplate {
        event,
        nav,
        summary_tags,
        exceptions,
        breadcrumbs,
        tags,
        contexts,
        request,
        user,
        event_nav,
        attachments,
        user_reports,
        own_feedback,
        measurements,
        raw_json,
        chrome,
    };

    Ok(render_template(&tmpl))
}

/// ASCII `filename` first, the exact name as `filename*` (RFC 6266, RFC 8187).
fn content_disposition(filename: &str) -> String {
    let ascii = filename.replace(
        |c: char| !c.is_ascii_alphanumeric() && !" ._()+@-".contains(c),
        "_",
    );
    let encoded =
        percent_encoding::utf8_percent_encode(filename, percent_encoding::NON_ALPHANUMERIC);
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Serves an attachment; forces `application/octet-stream` to avoid stored XSS via attacker-set content_type.
pub async fn download_attachment(
    active: ActiveOrg,
    State(_state): State<AppState>,
    ReadPool(pool): ReadPool,
    Path((project_id, event_id, filename)): Path<(u64, String, String)>,
) -> axum::response::Response {
    let project_id_i64 = match i64::try_from(project_id) {
        Ok(v) => v,
        Err(_) => return html_error(StatusCode::NOT_FOUND, "Attachment not found"),
    };
    if let Err(resp) =
        crate::orgs::extractor::require_project_scope(&active, &pool, project_id_i64).await
    {
        return resp;
    }
    match queries::event_supplements::get_attachment_data(
        &pool,
        project_id_i64,
        &event_id,
        &filename,
    )
    .await
    {
        Ok(Some((data, _content_type))) => (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/octet-stream".to_string(),
                ),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    content_disposition(&filename),
                ),
            ],
            data,
        )
            .into_response(),
        Ok(None) => html_error(StatusCode::NOT_FOUND, "Attachment not found"),
        Err(e) => HtmlError::from(e.context(format!(
            "attachment lookup failed: project {project_id} event {event_id} file {filename}"
        )))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;

    async fn download(
        pool: &crate::db::DbPool,
        project_id: u64,
        event_id: &str,
        filename: &str,
    ) -> axum::response::Response {
        let (state, _channels) = AppState::for_test(pool.clone());
        download_attachment(
            ActiveOrg::bare(1, None),
            State(state),
            ReadPool(pool.clone()),
            Path((project_id, event_id.to_string(), filename.to_string())),
        )
        .await
    }

    #[tokio::test]
    async fn download_attachment_is_scoped_to_the_events_project() {
        let pool = crate::db::open_test_pool().await;
        for project_id in [1i64, 2] {
            sqlx::query(sql!(
                "INSERT INTO projects (project_id, name) VALUES (?1, 'p')"
            ))
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        crate::queries::test_helpers::insert_test_event(&pool, "dl-1", 1, 1000, None, None, None)
            .await;
        sqlx::query(sql!(
            "INSERT INTO attachments (event_id, filename, data) VALUES ('dl-1', 'log.txt', ?1)"
        ))
        .bind(b"bytes".as_slice())
        .execute(&pool)
        .await
        .unwrap();

        let resp = download(&pool, 1, "dl-1", "log.txt").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"bytes");

        assert_eq!(
            download(&pool, 2, "dl-1", "log.txt").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn download_names_the_file_in_ascii_and_utf8() {
        let pool = crate::db::open_test_pool().await;
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, name) VALUES (1, 'p')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        crate::queries::test_helpers::insert_test_event(&pool, "dl-1", 1, 1000, None, None, None)
            .await;
        for (filename, expected) in [
            (
                "log.txt",
                "attachment; filename=\"log.txt\"; filename*=UTF-8''log%2Etxt",
            ),
            (
                "лог.txt",
                "attachment; filename=\"___.txt\"; filename*=UTF-8''%D0%BB%D0%BE%D0%B3%2Etxt",
            ),
            (
                "a\"b\r\nX: y.txt",
                "attachment; filename=\"a_b__X_ y.txt\"; filename*=UTF-8''a%22b%0D%0AX%3A%20y%2Etxt",
            ),
        ] {
            sqlx::query(sql!(
                "INSERT INTO attachments (event_id, filename, data) VALUES ('dl-1', ?1, ?2)"
            ))
            .bind(filename)
            .bind(b"bytes".as_slice())
            .execute(&pool)
            .await
            .unwrap();

            let resp = download(&pool, 1, "dl-1", filename).await;
            assert_eq!(resp.status(), StatusCode::OK, "{filename:?}");
            assert_eq!(
                resp.headers()[axum::http::header::CONTENT_DISPOSITION],
                expected
            );
        }
    }

    #[test]
    fn attachment_link_encodes_the_filename() {
        let html = EventDetailTemplate {
            event: queries::EventDetail {
                event_id: "e1".into(),
                item_type: crate::ingest::models::ItemType::Event,
                project_id: 7,
                fingerprint: None,
                timestamp: 1_700_000_000,
                level: None,
                title: None,
                platform: None,
                release: None,
                environment: None,
                server_name: None,
                transaction_name: None,
                sdk_name: None,
                sdk_version: None,
                received_at: 1_700_000_000,
                payload: serde_json::json!({}),
            },
            nav: Default::default(),
            summary_tags: Vec::new(),
            exceptions: Vec::new(),
            breadcrumbs: Vec::new(),
            tags: Vec::new(),
            contexts: Vec::new(),
            request: None,
            user: Default::default(),
            event_nav: Default::default(),
            attachments: vec![AttachmentInfo {
                id: 1,
                filename: "logs/a #1?.txt".into(),
                content_type: None,
                size: 5,
            }],
            user_reports: Vec::new(),
            own_feedback: None,
            measurements: Vec::new(),
            raw_json: "{}".into(),
            chrome: PageChrome::new(
                String::new(),
                crate::locale::default_locale(),
                "/web/projects/".into(),
            ),
        }
        .render()
        .unwrap();
        assert!(
            html.contains("/events/e1/attachments/logs%2Fa%20%231%3F.txt\""),
            "{html}"
        );
    }
}
