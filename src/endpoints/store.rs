use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;

use crate::endpoints::pipeline::{
    authenticate_and_prefilter, check_event_filter, parse_with_size_gate,
};
use crate::endpoints::responses::{
    error_response, overloaded_response, sentry_response, sentry_response_with_discarded,
};
use crate::ingest::envelope;
use crate::server::AppState;

pub async fn handle(
    State(state): State<AppState>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Path(project_id): Path<u64>,
    uri: Uri,
    headers: HeaderMap,
    request: Request,
) -> impl IntoResponse {
    let auth = match authenticate_and_prefilter(&state, &headers, &uri, project_id, addr).await {
        Ok(a) => a,
        Err(reject) => return reject.respond(request, &state).await,
    };
    let body = match Bytes::from_request(request, &state).await {
        Ok(b) => b,
        Err(rejection) => return rejection.into_response(),
    };

    let mut event = match parse_with_size_gate(&body, || {
        envelope::parse_store_body(&body, project_id, &auth)
    }) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("invalid event payload: {e}");
            return error_response(StatusCode::BAD_REQUEST, "invalid event payload")
                .into_response();
        }
    };
    crate::ingest::enrich::enrich_event(&mut event);

    if check_event_filter(&state, &event, project_id) {
        return sentry_response_with_discarded(&event.event_id, 1).into_response();
    }

    let event_id = event.event_id.clone();
    if state.writer.send_event(event).is_err() {
        return overloaded_response().into_response();
    }

    sentry_response(&event_id).into_response()
}
