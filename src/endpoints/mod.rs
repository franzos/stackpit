pub mod auth;
pub mod envelope;
pub mod minidump;
pub mod pipeline;
pub mod responses;
pub mod security;
pub mod store;

pub use pipeline::{authenticate_and_prefilter, check_event_filter, parse_with_size_gate};
pub use responses::{
    error_response, overloaded_response, sentry_response, sentry_response_with_discarded,
};

use crate::server::AppState;
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::header::CONTENT_ENCODING;
use axum::middleware::map_request;
use axum::routing::post;
use axum::Router;
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::limit::RequestBodyLimitLayer;

/// Ingest routes (envelope/store/security/minidump) with the tight body-limit
/// and decompression stack: compressed read -> decompress -> decompressed body.
/// `compressed_body_limit` caps the pre-decompression read; `max_body_size` the
/// post-decompression body. State is left unbound for the caller to wire.
pub(crate) fn routes(max_body_size: usize, compressed_body_limit: usize) -> Router<AppState> {
    let routes = Router::new()
        .route("/api/{project_id}/envelope/", post(envelope::handle))
        .route("/api/{project_id}/envelope", post(envelope::handle))
        .route("/api/{project_id}/store/", post(store::handle))
        .route("/api/{project_id}/store", post(store::handle))
        .route("/api/{project_id}/security/", post(security::handle))
        .route("/api/{project_id}/security", post(security::handle))
        .route("/api/{project_id}/minidump/", post(minidump::handle))
        .route("/api/{project_id}/minidump", post(minidump::handle));
    body_limits(routes, max_body_size, compressed_body_limit)
}

/// The body-limit/decompression stack, split out so it can be exercised without
/// an `AppState`. `DefaultBodyLimit` must track `max_body_size` or axum's 2MiB
/// extractor default silently caps the operator's configured limit.
fn body_limits<S>(
    router: Router<S>,
    max_body_size: usize,
    compressed_body_limit: usize,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(DefaultBodyLimit::max(max_body_size))
        .layer(RequestBodyLimitLayer::new(max_body_size))
        .layer(RequestDecompressionLayer::new())
        .layer(RequestBodyLimitLayer::new(compressed_body_limit))
        .layer(map_request(drop_noop_content_encoding))
}

/// SDKs send `Content-Encoding` empty or as `utf-8` on plain bodies, which the decompression layer would answer with a 415.
async fn drop_noop_content_encoding(mut request: Request) -> Request {
    let headers = request.headers_mut();
    if headers.get(CONTENT_ENCODING).is_some_and(|value| {
        let value = value.as_bytes().trim_ascii();
        value.is_empty() || value.eq_ignore_ascii_case(b"utf-8")
    }) {
        headers.remove(CONTENT_ENCODING);
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Multipart;
    use axum::http::{HeaderValue, Request, StatusCode};
    use tower::ServiceExt;

    fn limited_app(max_body_size: usize) -> Router {
        let routes = Router::new()
            .route(
                "/bytes",
                post(|body: axum::body::Bytes| async move { body.len().to_string() }),
            )
            .route(
                "/multipart",
                post(|mut mp: Multipart| async move {
                    let mut seen = 0usize;
                    while let Ok(Some(field)) = mp.next_field().await {
                        seen += field.bytes().await.map(|b| b.len()).unwrap_or(0);
                    }
                    seen.to_string()
                }),
            );
        body_limits(routes, max_body_size, max_body_size * 2)
    }

    async fn post_bytes(path: &str, len: usize, content_type: &str) -> StatusCode {
        // 8MiB configured limit: well above axum's 2MiB extractor default.
        let app = limited_app(8 * 1024 * 1024);
        let body = vec![b'x'; len];
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", content_type)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    // Regression: the configured max_body_size must be authoritative for the
    // Bytes extractor, not axum's 2MiB DefaultBodyLimit.
    #[tokio::test]
    async fn body_above_axum_default_but_under_configured_limit_is_accepted() {
        assert_eq!(
            post_bytes("/bytes", 3 * 1024 * 1024, "application/octet-stream").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn body_above_configured_limit_is_rejected() {
        assert_eq!(
            post_bytes("/bytes", 9 * 1024 * 1024, "application/octet-stream").await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    // The minidump handler reads through Multipart, which honors the same limit.
    #[tokio::test]
    async fn multipart_above_axum_default_is_accepted() {
        let boundary = "X-BOUNDARY";
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"upload_file_minidump\"; filename=\"d.dmp\"\r\n\r\n"
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        let mut body = head.into_bytes();
        body.resize(body.len() + 3 * 1024 * 1024, b'x');
        body.extend_from_slice(tail.as_bytes());

        let app = limited_app(8 * 1024 * 1024);
        let status = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/multipart")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK);
    }

    use crate::ingest::failure_limiter::{new_failure_limiter, SharedFailureLimiter};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    const VALID_KEY: &str = "0123456789abcdef0123456789abcdef";

    fn streamed_request(
        uri: &str,
        chunks: usize,
        chunk_len: usize,
    ) -> (Request<Body>, Arc<AtomicBool>) {
        use futures::StreamExt;

        let polled = Arc::new(AtomicBool::new(false));
        let flag = polled.clone();
        let stream = futures::stream::iter(0..chunks).map(move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'x'; chunk_len]))
        });
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .body(Body::from_stream(stream))
            .unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:40000".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        (req, polled)
    }

    // A streamed body over the compressed limit surfaces as 400, so that limit sits above max_body_size here.
    fn ingest_app(state: AppState) -> Router {
        routes(1024, 64 * 1024).with_state(state)
    }

    #[tokio::test]
    async fn unauthenticated_requests_never_poll_the_body() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        let refused_key = format!("/api/1/envelope?sentry_key={}", "k".repeat(300));
        for path in [refused_key.as_str(), "/api/1/store", "/api/1/security"] {
            let (req, polled) = streamed_request(path, 1, 16);
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(!polled.load(Ordering::SeqCst), "{path} polled the body");
        }
    }

    #[tokio::test]
    async fn rate_limited_requests_with_a_valid_key_read_the_body() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (mut state, _chans) = AppState::for_test(pool);
        state.filter_engine = Arc::new(crate::filter::FilterEngine::new(
            Default::default(),
            1,
            Vec::new(),
            Vec::new(),
        ));
        assert!(state
            .filter_engine
            .pre_filter_check(VALID_KEY, 1, None, None)
            .is_ok());
        let app = ingest_app(state);

        for path in ["/api/1/envelope", "/api/1/store", "/api/1/security"] {
            let (req, polled) = streamed_request(&format!("{path}?sentry_key={VALID_KEY}"), 1, 16);
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
            assert!(resp.headers().contains_key("retry-after"), "{path}");
            assert!(polled.load(Ordering::SeqCst), "{path} left the body unread");
        }
    }

    #[tokio::test]
    async fn oversize_streamed_body_with_a_valid_key_is_rejected_with_413() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        for path in ["/api/1/envelope", "/api/1/store", "/api/1/security"] {
            let (req, _polled) =
                streamed_request(&format!("{path}?sentry_key={VALID_KEY}"), 4, 1024);
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }
    }

    const EVENT_ID: &str = "00000000000000000000000000000001";

    fn envelope_body(header: &str) -> String {
        format!("{header}\n{{\"type\":\"event\"}}\n{{\"event_id\":\"{EVENT_ID}\"}}\n")
    }

    fn ingest_request(uri: &str, body: impl Into<Body>) -> Request<Body> {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .body(body.into())
            .unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:40000".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        req
    }

    /// One body frame per item; polling past the last one panics.
    fn frames_then_panic(frames: Vec<Vec<u8>>, polled: Arc<AtomicUsize>) -> Body {
        let mut frames = frames.into_iter();
        Body::from_stream(futures::stream::poll_fn(move |_| {
            let frame = frames.next().expect("body polled past the allowed frames");
            polled.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(frame)))
        }))
    }

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Starts two failures short of the budget, so exactly one more is told apart from none or two.
    fn nearly_spent_limiter() -> SharedFailureLimiter {
        let limiter = new_failure_limiter();
        for _ in 0..98 {
            limiter.record_failure("127.0.0.1");
        }
        limiter
    }

    fn assert_one_failure_recorded(limiter: &SharedFailureLimiter, case: &str) {
        assert!(
            !limiter.is_over_budget("127.0.0.1"),
            "{case}: more than one"
        );
        limiter.record_failure("127.0.0.1");
        assert!(limiter.is_over_budget("127.0.0.1"), "{case}: none");
    }

    #[tokio::test]
    async fn empty_and_utf8_content_encoding_are_accepted() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        for (encoding, expected) in [
            ("", StatusCode::OK),
            (" ", StatusCode::OK),
            ("utf-8", StatusCode::OK),
            ("UTF-8", StatusCode::OK),
            ("compress", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ] {
            let uri = format!("/api/1/envelope?sentry_key={VALID_KEY}");
            let mut req = ingest_request(&uri, envelope_body("{}"));
            req.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static(encoding));
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(status, expected, "{encoding:?}");
        }
    }

    #[tokio::test]
    async fn brotli_and_deflate_bodies_are_accepted() {
        let compressor = Router::new()
            .route("/", axum::routing::get(|| async { envelope_body("{}") }))
            .layer(tower_http::compression::CompressionLayer::new());
        let resp = compressor
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("accept-encoding", "br")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers()[CONTENT_ENCODING], "br");
        let brotli = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();

        // zlib-wrapped `envelope_body("{}")`
        let deflate: &[u8] = b"\
            \x78\xda\xab\xae\xe5\xaa\x56\x2a\xa9\x2c\x48\x55\xb2\x52\x4a\x2d\x4b\xcd\
            \x2b\x51\x02\x09\x80\x59\xf1\x99\x29\x40\x41\x03\xfc\xc0\x10\xa8\x1e\x00\
            \xbb\x95\x11\xbe\
            ";

        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);
        for (encoding, body) in [("br", brotli.to_vec()), ("deflate", deflate.to_vec())] {
            let uri = format!("/api/1/envelope?sentry_key={VALID_KEY}");
            let mut req = ingest_request(&uri, body);
            req.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static(encoding));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{encoding}");
            assert!(body_text(resp).await.contains(EVENT_ID), "{encoding}");
        }
    }

    #[tokio::test]
    async fn envelope_key_is_read_from_the_header_dsn() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state.clone());

        let body = envelope_body(&format!(r#"{{"dsn":"https://{VALID_KEY}@host/99"}}"#));
        let frames: Vec<_> = body
            .as_bytes()
            .chunks(10)
            .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
            .collect();
        let body = Body::from_stream(futures::stream::iter(frames));
        let resp = app
            .oneshot(ingest_request("/api/1/envelope", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp).await.contains(EVENT_ID));
        assert_eq!(state.auth_cache.get(VALID_KEY).unwrap().project_id, 1);
    }

    #[tokio::test]
    async fn header_dsn_with_escaped_slashes_is_read() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        let body = envelope_body(&format!(r#"{{"dsn":"https:\/\/{VALID_KEY}@host\/1"}}"#));
        let resp = app
            .oneshot(ingest_request("/api/1/envelope", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn oversize_body_with_a_header_dsn_is_400() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        let mut body = envelope_body(&format!(r#"{{"dsn":"https://{VALID_KEY}@host/1"}}"#));
        body.push_str(&"x".repeat(2048));
        let frames: Vec<_> = body
            .as_bytes()
            .chunks(512)
            .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
            .collect();
        let body = Body::from_stream(futures::stream::iter(frames));
        let resp = app
            .oneshot(ingest_request("/api/1/envelope", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn keyless_envelope_without_a_dsn_is_401_and_counts() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (mut state, _chans) = AppState::for_test(pool);

        for body in [envelope_body("{}"), envelope_body("nope"), String::new()] {
            state.ingest_failure_limiter = nearly_spent_limiter();
            let req = ingest_request("/api/1/envelope", body.clone());
            let status = ingest_app(state.clone())
                .oneshot(req)
                .await
                .unwrap()
                .status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
            assert_one_failure_recorded(&state.ingest_failure_limiter, &body);
        }
    }

    #[tokio::test]
    async fn over_budget_keyless_envelope_is_not_read() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        for _ in 0..100 {
            state.ingest_failure_limiter.record_failure("127.0.0.1");
        }

        let (req, polled) = streamed_request("/api/1/envelope", 1, 16);
        let status = ingest_app(state).oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(!polled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn budget_spent_during_the_header_read_refuses_the_key() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let limiter = state.ingest_failure_limiter.clone();
        let line = format!("{{\"dsn\":\"https://{VALID_KEY}@host/1\"}}\n");
        let body = Body::from_stream(futures::stream::once(async move {
            for _ in 0..100 {
                limiter.record_failure("127.0.0.1");
            }
            Ok::<_, std::io::Error>(line.into_bytes())
        }));

        let resp = ingest_app(state.clone())
            .oneshot(ingest_request("/api/1/envelope", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(state.auth_cache.get(VALID_KEY).is_none());
    }

    #[tokio::test]
    async fn keyless_body_is_read_to_the_first_newline_only() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (mut state, _chans) = AppState::for_test(pool);

        let refused = format!("{{\"dsn\":\"https://{}@host/1\"}}\n", "k".repeat(300));
        for (case, frames) in [
            ("no dsn", vec![b"{}".to_vec(), b"\n".to_vec()]),
            ("refused key", vec![refused.into_bytes()]),
            ("no newline in 16 KiB", vec![vec![b' '; 1024]; 16]),
        ] {
            state.ingest_failure_limiter = nearly_spent_limiter();
            let app = routes(64 * 1024, 64 * 1024).with_state(state.clone());
            let polled = Arc::new(AtomicUsize::new(0));
            let expected = frames.len();
            let body = frames_then_panic(frames, polled.clone());
            let req = ingest_request("/api/1/envelope", body);
            let status = app.oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}");
            assert_eq!(polled.load(Ordering::SeqCst), expected, "{case}");
            assert_one_failure_recorded(&state.ingest_failure_limiter, case);
        }
    }

    #[tokio::test]
    async fn non_json_first_line_is_400() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, _chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        for body in [envelope_body("nope"), envelope_body(""), String::new()] {
            let uri = format!("/api/1/envelope?sentry_key={VALID_KEY}");
            let req = ingest_request(&uri, body.clone());
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        }
    }

    #[tokio::test]
    async fn repeated_session_error_is_queued_as_errored_once() {
        let pool = crate::queries::test_helpers::open_test_db().await;
        let (state, mut chans) = AppState::for_test(pool);
        let app = ingest_app(state);

        let uri = format!("/api/1/envelope?sentry_key={VALID_KEY}");
        let body = "{}\n{\"type\":\"session\"}\n{\"sid\":\"s1\",\"status\":\"ok\",\"errors\":1}\n";
        let mut errored = Vec::new();
        for _ in 0..3 {
            let req = ingest_request(&uri, body);
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::OK);
            let Ok(crate::writer::WriteMsg::Event(event)) = chans.writer_rx.try_recv() else {
                panic!("no event queued");
            };
            errored.push(event.session_buckets[0].errored);
        }
        assert_eq!(errored, [1, 0, 0]);
    }
}
