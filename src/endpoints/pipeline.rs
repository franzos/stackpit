use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};

use crate::filter::{FilterEngine, FilterVerdict, PreFilterReject};
use crate::ingest::auth::SentryAuth;
use crate::ingest::models::StorableEvent;
use crate::server::AppState;
use crate::util::network;

use super::responses::{rate_limited_response_with_retry, sentry_response};

/// A rejection from [`authenticate_and_prefilter`], raised before the body is read.
pub struct PreBodyReject {
    pub response: Response,
    /// Hyper resets a connection whose body is unread, so a client with an accepted key gets its body drained first.
    pub drain_body: bool,
}

impl PreBodyReject {
    fn without_body(response: Response) -> Self {
        Self {
            response,
            drain_body: false,
        }
    }

    pub async fn respond(self, request: Request, state: &AppState) -> Response {
        if self.drain_body {
            let _ = Bytes::from_request(request, state).await;
        }
        self.response
    }
}

#[allow(clippy::result_large_err)]
pub async fn authenticate_and_prefilter(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    project_id: u64,
    addr: std::net::SocketAddr,
) -> Result<SentryAuth, PreBodyReject> {
    let client_ip = check_failure_budget(state, headers, addr)?;
    let key = super::auth::request_key(headers, uri);
    authenticate_key_and_prefilter(state, headers, key, project_id, client_ip.as_deref()).await
}

/// Returns the client IP, or a 429 once that IP has spent its auth-failure budget.
#[allow(clippy::result_large_err)]
pub fn check_failure_budget(
    state: &AppState,
    headers: &HeaderMap,
    addr: std::net::SocketAddr,
) -> Result<Option<String>, PreBodyReject> {
    // Per-IP auth-failure cutoff: an IP flooding bad keys is rejected before any DB lookup, and successful auth records nothing so a valid key is never limited.
    let client_ip = network::extract_client_ip(headers, Some(addr), &state.trusted_proxies);
    if let Some(ip) = client_ip.as_deref() {
        if state.ingest_failure_limiter.is_over_budget(ip) {
            return Err(PreBodyReject::without_body(
                rate_limited_response_with_retry(60).into_response(),
            ));
        }
    }
    Ok(client_ip)
}

/// [`authenticate_and_prefilter`] for a key the caller looked up; the caller runs [`check_failure_budget`] first.
#[allow(clippy::result_large_err)]
pub async fn authenticate_key_and_prefilter(
    state: &AppState,
    headers: &HeaderMap,
    key: Option<SentryAuth>,
    project_id: u64,
    client_ip: Option<&str>,
) -> Result<SentryAuth, PreBodyReject> {
    let auth = match super::auth::authenticate(state, key, project_id).await {
        Ok(auth) => auth,
        Err(resp) => {
            // Only client-fault denials spend the budget; a 500 is our own DB outage.
            if is_client_fault(resp.status()) {
                if let Some(ip) = client_ip {
                    state.ingest_failure_limiter.record_failure(ip);
                }
            }
            return Err(PreBodyReject::without_body(resp));
        }
    };
    pre_filter(
        &state.filter_engine,
        headers,
        &auth.sentry_key,
        project_id,
        client_ip,
    )?;
    Ok(auth)
}

/// Whether an auth rejection is the client's fault (bad/unknown key, archived, max projects) rather than an internal 500, which must not spend a budget.
fn is_client_fault(status: axum::http::StatusCode) -> bool {
    status != axum::http::StatusCode::INTERNAL_SERVER_ERROR
}

/// Run a body's parse off the reactor once it exceeds `INLINE_CPU_MAX_BYTES`,
/// the same threshold the writer uses for compression.
pub fn parse_with_size_gate<T>(body: &[u8], parse: impl FnOnce() -> T) -> T {
    if body.len() > crate::util::INLINE_CPU_MAX_BYTES {
        crate::writer::block_in_place_if_multi_thread(parse)
    } else {
        parse()
    }
}

/// Run the event through the filter engine. Returns `true` when dropped, and
/// records the reason in discard_stats.
pub fn check_event_filter(state: &AppState, event: &StorableEvent, project_id: u64) -> bool {
    if let FilterVerdict::Drop { reason } = state.filter_engine.check(event) {
        tracing::debug!("filtered event {}: {reason}", event.event_id);
        state
            .discard_stats
            .record(project_id, reason.as_str(), None);
        return true;
    }
    false
}

/// Pre-body checks (user-agent blocks, IP blocks, rate limits) against a
/// single filter snapshot. Rejects early if anything trips.
#[allow(clippy::result_large_err)]
pub fn pre_filter(
    filter_engine: &FilterEngine,
    headers: &HeaderMap,
    sentry_key: &str,
    project_id: u64,
    client_ip: Option<&str>,
) -> Result<(), PreBodyReject> {
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok());

    let reject = match filter_engine.pre_filter_check(sentry_key, project_id, ua, client_ip) {
        Ok(()) => return Ok(()),
        Err(reject) => reject,
    };
    let placeholder = || sentry_response(&uuid::Uuid::new_v4().to_string()).into_response();
    Err(match reject {
        PreFilterReject::RateLimited(retry_after) => PreBodyReject {
            response: rate_limited_response_with_retry(retry_after).into_response(),
            drain_body: true,
        },
        PreFilterReject::DroppedUserAgent => PreBodyReject {
            response: placeholder(),
            drain_body: true,
        },
        PreFilterReject::DroppedIp => PreBodyReject::without_body(placeholder()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::failure_limiter::new_failure_limiter;
    use axum::http::StatusCode;

    #[test]
    fn only_internal_errors_are_exempt_from_the_budget() {
        assert!(!is_client_fault(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_client_fault(StatusCode::UNAUTHORIZED));
        assert!(is_client_fault(StatusCode::FORBIDDEN));
    }

    #[test]
    fn internal_errors_never_trip_the_limiter_but_denials_do() {
        let limiter = new_failure_limiter();
        for _ in 0..500 {
            if is_client_fault(StatusCode::INTERNAL_SERVER_ERROR) {
                limiter.record_failure("ip");
            }
        }
        assert!(!limiter.is_over_budget("ip"));
        for _ in 0..500 {
            if is_client_fault(StatusCode::UNAUTHORIZED) {
                limiter.record_failure("ip");
            }
        }
        assert!(limiter.is_over_budget("ip"));
    }

    #[test]
    fn size_gate_runs_the_closure_below_the_threshold() {
        let body = vec![b'x'; crate::util::INLINE_CPU_MAX_BYTES];
        let out = parse_with_size_gate(&body, || body.len() + 1);
        assert_eq!(out, body.len() + 1);
    }

    #[test]
    fn size_gate_runs_the_closure_above_the_threshold() {
        let body = vec![b'x'; crate::util::INLINE_CPU_MAX_BYTES + 1];
        let out = parse_with_size_gate(&body, || body.len() + 1);
        assert_eq!(out, body.len() + 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn size_gate_blocks_in_place_on_a_multi_thread_runtime() {
        let body = vec![b'x'; crate::util::INLINE_CPU_MAX_BYTES + 1];
        let out = parse_with_size_gate(&body, || body.len() + 1);
        assert_eq!(out, body.len() + 1);
    }
}
