use std::borrow::Cow;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use futures_util::{stream, StreamExt};

use crate::endpoints::auth::request_key;
use crate::endpoints::pipeline::{authenticate_key_and_prefilter, check_failure_budget};
use crate::endpoints::{
    check_event_filter, error_response, overloaded_response, parse_with_size_gate, sentry_response,
    sentry_response_with_discarded,
};
use crate::ingest::auth::{extract_from_dsn, SentryAuth};
use crate::ingest::envelope;
use crate::ingest::models::{count_errored_once, StorableAttachment, StorableEvent};
use crate::server::AppState;

/// Most of a body that is read before a key has been accepted.
const MAX_KEYLESS_HEADER_BYTES: usize = 16 * 1024;

#[derive(serde::Deserialize)]
struct HeaderDsn<'a> {
    #[serde(borrow)]
    dsn: Option<Cow<'a, str>>,
}

fn key_from_header_line(line: &[u8]) -> Option<SentryAuth> {
    let header: HeaderDsn = serde_json::from_slice(line).ok()?;
    let (auth, _) = extract_from_dsn(&header.dsn?)?;
    Some(auth)
}

/// Take the key from the envelope header, polling the body no further than its
/// first newline. The returned request still yields the whole body.
async fn key_from_body(request: Request) -> (Option<SentryAuth>, Request) {
    let (parts, body) = request.into_parts();
    let mut frames = body.into_data_stream();
    let mut head = Vec::new();
    let mut line_end = None;
    while line_end.is_none() && head.len() < MAX_KEYLESS_HEADER_BYTES {
        let Some(Ok(frame)) = frames.next().await else {
            break;
        };
        let searched = frame.len().min(MAX_KEYLESS_HEADER_BYTES - head.len());
        line_end = memchr::memchr(b'\n', &frame[..searched]).map(|i| head.len() + i);
        head.extend_from_slice(&frame);
    }
    let key = line_end.and_then(|end| key_from_header_line(&head[..end]));

    let head = stream::iter([Ok::<_, axum::Error>(Bytes::from(head))]);
    let body = Body::from_stream(head.chain(frames));
    (key, Request::from_parts(parts, body))
}

pub async fn handle(
    State(state): State<AppState>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Path(project_id): Path<u64>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> impl IntoResponse {
    let client_ip = match check_failure_budget(&state, &headers, addr) {
        Ok(ip) => ip,
        Err(reject) => return reject.respond(request, &state).await,
    };
    let (key, request) = match request_key(&headers, &uri) {
        Some(key) => (Some(key), request),
        None => {
            let (key, request) = key_from_body(request).await;
            // The client decides how long that read takes, so the budget may be spent by now.
            if let Err(reject) = check_failure_budget(&state, &headers, addr) {
                return reject.respond(request, &state).await;
            }
            (key, request)
        }
    };
    let auth = match authenticate_key_and_prefilter(
        &state,
        &headers,
        key,
        project_id,
        client_ip.as_deref(),
    )
    .await
    {
        Ok(a) => a,
        Err(reject) => return reject.respond(request, &state).await,
    };
    let body = match Bytes::from_request(request, &state).await {
        Ok(b) => b,
        Err(rejection) => return rejection.into_response(),
    };

    let parsed = match parse_with_size_gate(&body, || envelope::parse(&body, project_id, &auth)) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("envelope parse error: {e}");
            return error_response(StatusCode::BAD_REQUEST, "invalid envelope").into_response();
        }
    };

    let event_id = parsed
        .events
        .first()
        .map(|e| e.event_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let event_count = parsed.events.len();
    let mut filtered = 0usize;
    let mut pending_attachments = parsed.attachments;

    // Enrich, filter, and resolve attachments for every event first, so the whole envelope can queue all-or-nothing below; accepting a prefix and then 503-ing would make a retrying SDK re-send already-accepted events.
    let mut to_send: Vec<(StorableEvent, Vec<StorableAttachment>)> = Vec::new();
    for mut event in parsed.events {
        crate::ingest::enrich::enrich_event(&mut event);

        if check_event_filter(&state, &event, project_id) {
            filtered += 1;
            continue;
        }
        // Not in the writer: a retried batch would find its own marks and lose the count.
        count_errored_once(&state.errored_sessions, &mut event.session_buckets);

        // Sentry's spec ties attachments to the envelope-level event_id.
        // If there's an explicit ID, only the matching event gets them.
        // No ID + single event? That event gets everything. Multi-event
        // envelopes without an ID? Nobody gets attachments.
        let is_target = match &parsed.envelope_event_id {
            Some(eid) => *eid == event.event_id,
            None => event_count == 1,
        };

        let atts: Vec<_> = if is_target {
            pending_attachments
                .drain(..)
                .map(|mut a| {
                    a.event_id = event.event_id.clone();
                    a
                })
                .collect()
        } else {
            Vec::new()
        };

        to_send.push((event, atts));
    }

    let accepted = to_send.len();
    if !state.writer.send_envelope(to_send) {
        return overloaded_response().into_response();
    }

    // Return 200 even when fully filtered: don't leak filter info to clients.
    if accepted == 0 && filtered > 0 {
        tracing::debug!("all {filtered} event(s) in envelope were filtered");
    }

    if filtered > 0 {
        return sentry_response_with_discarded(&event_id, filtered).into_response();
    }

    sentry_response(&event_id).into_response()
}
