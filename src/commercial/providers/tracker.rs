use crate::domain::IntegrationKind;
use serde::Deserialize;

/// Issue-creation responses are a few KB; cap the read so a malicious or
/// misbehaving tracker endpoint can't stream unbounded data into memory.
const MAX_TRACKER_RESP: usize = 256 * 1024;
/// Trackers cap issue titles; Stackpit issue titles are raw error strings.
const MAX_TITLE: usize = 240;

pub struct TrackerTarget {
    pub base_url: String,
    pub owner: Option<String>,
    pub repo: Option<String>,
    /// GitLab's URL-encoded namespace path, taken wherever its API takes a numeric project id.
    pub gitlab_path: Option<String>,
}

/// Why a tracker call did not produce an issue. Split by who can fix it: a
/// caller can correct [`Rejected`](TrackerError::Rejected) and
/// [`Config`](TrackerError::Config); the others are the tracker's problem.
#[derive(Debug)]
pub enum TrackerError {
    /// The tracker refused the request as sent (4xx).
    Rejected(reqwest::StatusCode),
    /// Unreachable, timed out, or failing on its side.
    Unavailable(String),
    /// The target is incomplete for this kind, or the kind is not a tracker.
    Config(String),
    /// The tracker answered with something unusable.
    BadResponse(String),
}

impl std::fmt::Display for TrackerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackerError::Rejected(status) => write!(f, "tracker rejected the request: {status}"),
            TrackerError::Unavailable(m) => write!(f, "tracker unavailable: {m}"),
            TrackerError::Config(m) => write!(f, "tracker misconfigured: {m}"),
            TrackerError::BadResponse(m) => write!(f, "unusable tracker response: {m}"),
        }
    }
}

pub struct NewExternalIssue<'a> {
    pub title: &'a str,
    pub body: &'a str,
}

#[derive(Debug)]
pub struct CreatedExternalIssue {
    pub external_id: String,
    pub external_url: String,
    /// State as of creation, normalised - nothing polls the forge, so it's never refreshed.
    pub external_state: Option<String>,
}

/// GitHub and Forgejo say `open`, GitLab says `opened`; the row stores `open` either way.
fn normalize_state(state: Option<&str>) -> Option<String> {
    match state?.trim() {
        "" => None,
        "opened" => Some("open".to_string()),
        "closed" => Some("closed".to_string()),
        other => Some(other.to_string()),
    }
}

pub fn issue_api_url(
    kind: IntegrationKind,
    target: &TrackerTarget,
) -> Result<String, TrackerError> {
    let base = target.base_url.trim_end_matches('/');
    let missing = |field: &str| TrackerError::Config(format!("missing {field}"));
    match kind {
        IntegrationKind::GitHub | IntegrationKind::Forgejo => {
            let owner = target.owner.as_deref().ok_or_else(|| missing("owner"))?;
            let repo = target.repo.as_deref().ok_or_else(|| missing("repo"))?;
            let api = if kind == IntegrationKind::Forgejo && !base.ends_with("/api/v1") {
                "/api/v1"
            } else {
                ""
            };
            Ok(format!("{base}{api}/repos/{owner}/{repo}/issues"))
        }
        IntegrationKind::GitLab => {
            let path = target
                .gitlab_path
                .as_deref()
                .ok_or_else(|| missing("gitlab project path"))?;
            Ok(format!("{base}/api/v4/projects/{path}/issues"))
        }
        IntegrationKind::Webhook | IntegrationKind::Slack | IntegrationKind::Email => {
            Err(not_a_tracker(kind))
        }
    }
}

fn not_a_tracker(kind: IntegrationKind) -> TrackerError {
    TrackerError::Config(format!("{kind} is not a tracker kind"))
}

fn capped_title(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TITLE)
        .collect()
}

pub async fn create_issue(
    client: &reqwest::Client,
    kind: IntegrationKind,
    target: &TrackerTarget,
    token: &str,
    issue: &NewExternalIssue<'_>,
) -> Result<CreatedExternalIssue, TrackerError> {
    let url = issue_api_url(kind, target)?;
    let title = capped_title(issue.title);
    let req = match kind {
        IntegrationKind::GitHub | IntegrationKind::Forgejo => client
            .post(&url)
            .header("Authorization", format!("token {token}"))
            .header("User-Agent", "stackpit")
            .json(&serde_json::json!({ "title": title, "body": issue.body })),
        IntegrationKind::GitLab => client
            .post(&url)
            .header("PRIVATE-TOKEN", token)
            .json(&serde_json::json!({ "title": title, "description": issue.body })),
        IntegrationKind::Webhook | IntegrationKind::Slack | IntegrationKind::Email => {
            return Err(not_a_tracker(kind))
        }
    };

    // Own send/status-check here (not send_and_check, which discards the body
    // we need). Status only in errors, never the body -- a 4xx can reflect
    // submitted input, so keep it out of the error message.
    let resp = req
        .send()
        .await
        .map_err(|e| TrackerError::Unavailable(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(if status.is_client_error() {
            TrackerError::Rejected(status)
        } else {
            TrackerError::Unavailable(format!("tracker returned {status}"))
        });
    }
    let body = read_capped(resp, MAX_TRACKER_RESP).await?;
    parse_created(kind, &body)
}

async fn read_capped(mut resp: reqwest::Response, max: usize) -> Result<String, TrackerError> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| TrackerError::Unavailable(e.to_string()))?
    {
        buf.extend_from_slice(&chunk);
        if buf.len() > max {
            return Err(TrackerError::BadResponse(format!(
                "response exceeded {max} bytes"
            )));
        }
    }
    String::from_utf8(buf).map_err(|e| TrackerError::BadResponse(e.to_string()))
}

fn parse_created(kind: IntegrationKind, body: &str) -> Result<CreatedExternalIssue, TrackerError> {
    let created = match kind {
        IntegrationKind::GitHub | IntegrationKind::Forgejo => {
            #[derive(Deserialize)]
            struct Resp {
                number: i64,
                html_url: String,
                state: Option<String>,
            }
            let r: Resp =
                serde_json::from_str(body).map_err(|e| TrackerError::BadResponse(e.to_string()))?;
            CreatedExternalIssue {
                external_id: r.number.to_string(),
                external_url: r.html_url,
                external_state: normalize_state(r.state.as_deref()),
            }
        }
        IntegrationKind::GitLab => {
            #[derive(Deserialize)]
            struct Resp {
                iid: i64,
                web_url: String,
                state: Option<String>,
            }
            let r: Resp =
                serde_json::from_str(body).map_err(|e| TrackerError::BadResponse(e.to_string()))?;
            CreatedExternalIssue {
                external_id: r.iid.to_string(),
                external_url: r.web_url,
                external_state: normalize_state(r.state.as_deref()),
            }
        }
        IntegrationKind::Webhook | IntegrationKind::Slack | IntegrationKind::Email => {
            return Err(not_a_tracker(kind))
        }
    };

    // external_url comes from the (possibly self-hosted/hostile) tracker
    // response and is later rendered as an href; reject non-http(s) schemes
    // to close off javascript:/data: XSS.
    let scheme_ok =
        created.external_url.starts_with("https://") || created.external_url.starts_with("http://");
    if !scheme_ok {
        return Err(TrackerError::BadResponse(
            "tracker returned a non-http(s) issue url".to_string(),
        ));
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::IntegrationKind;

    #[test]
    fn issue_api_url_github_and_forgejo_use_repos_path() {
        let target = TrackerTarget {
            base_url: "https://github.example".into(),
            owner: Some("acme".into()),
            repo: Some("backend".into()),
            gitlab_path: None,
        };
        assert_eq!(
            issue_api_url(IntegrationKind::GitHub, &target).unwrap(),
            "https://github.example/repos/acme/backend/issues"
        );
        assert_eq!(
            issue_api_url(IntegrationKind::Forgejo, &target).unwrap(),
            "https://github.example/api/v1/repos/acme/backend/issues"
        );
    }

    #[test]
    fn issue_api_url_forgejo_takes_a_plain_or_an_api_base() {
        for base in [
            "https://forgejo.example",
            "https://forgejo.example/",
            "https://forgejo.example/api/v1",
            "https://forgejo.example/api/v1/",
        ] {
            let target = TrackerTarget {
                base_url: base.into(),
                owner: Some("acme".into()),
                repo: Some("backend".into()),
                gitlab_path: None,
            };
            assert_eq!(
                issue_api_url(IntegrationKind::Forgejo, &target).unwrap(),
                "https://forgejo.example/api/v1/repos/acme/backend/issues",
                "{base}"
            );
        }
    }

    #[test]
    fn issue_api_url_missing_owner_or_repo_errors() {
        let no_owner = TrackerTarget {
            base_url: "https://github.example".into(),
            owner: None,
            repo: Some("backend".into()),
            gitlab_path: None,
        };
        assert!(issue_api_url(IntegrationKind::GitHub, &no_owner).is_err());

        let no_repo = TrackerTarget {
            base_url: "https://github.example".into(),
            owner: Some("acme".into()),
            repo: None,
            gitlab_path: None,
        };
        assert!(issue_api_url(IntegrationKind::Forgejo, &no_repo).is_err());
    }

    #[test]
    fn issue_api_url_gitlab_uses_the_encoded_path() {
        let target = TrackerTarget {
            base_url: "https://gitlab.example/".into(),
            owner: None,
            repo: None,
            gitlab_path: Some("acme%2Fbackend".into()),
        };
        assert_eq!(
            issue_api_url(IntegrationKind::GitLab, &target).unwrap(),
            "https://gitlab.example/api/v4/projects/acme%2Fbackend/issues"
        );
    }

    #[test]
    fn issue_api_url_gitlab_missing_path_errors() {
        let target = TrackerTarget {
            base_url: "https://gitlab.example".into(),
            owner: None,
            repo: None,
            gitlab_path: None,
        };
        assert!(issue_api_url(IntegrationKind::GitLab, &target).is_err());
    }

    #[test]
    fn parse_created_github_and_forgejo_shape() {
        let body = r#"{"number":42,"html_url":"https://github.com/acme/backend/issues/42"}"#;
        let created = parse_created(IntegrationKind::GitHub, body).unwrap();
        assert_eq!(created.external_id, "42");
        assert_eq!(
            created.external_url,
            "https://github.com/acme/backend/issues/42"
        );

        let created = parse_created(IntegrationKind::Forgejo, body).unwrap();
        assert_eq!(created.external_id, "42");
    }

    #[test]
    fn created_state_is_normalised_across_forges() {
        let gh = r#"{"number":1,"html_url":"https://x.test/1","state":"open"}"#;
        assert_eq!(
            parse_created(IntegrationKind::GitHub, gh)
                .unwrap()
                .external_state
                .as_deref(),
            Some("open")
        );

        let gl = r#"{"iid":1,"web_url":"https://x.test/1","state":"opened"}"#;
        assert_eq!(
            parse_created(IntegrationKind::GitLab, gl)
                .unwrap()
                .external_state
                .as_deref(),
            Some("open")
        );

        let closed = r#"{"iid":1,"web_url":"https://x.test/1","state":"closed"}"#;
        assert_eq!(
            parse_created(IntegrationKind::GitLab, closed)
                .unwrap()
                .external_state
                .as_deref(),
            Some("closed")
        );
    }

    #[test]
    fn created_state_is_none_when_the_forge_omits_it() {
        let body = r#"{"number":1,"html_url":"https://x.test/1"}"#;
        assert!(parse_created(IntegrationKind::GitHub, body)
            .unwrap()
            .external_state
            .is_none());

        let blank = r#"{"number":1,"html_url":"https://x.test/1","state":"  "}"#;
        assert!(parse_created(IntegrationKind::GitHub, blank)
            .unwrap()
            .external_state
            .is_none());
    }

    #[test]
    fn parse_created_gitlab_shape() {
        let body = r#"{"iid":7,"web_url":"https://gitlab.example/acme/backend/-/issues/7"}"#;
        let created = parse_created(IntegrationKind::GitLab, body).unwrap();
        assert_eq!(created.external_id, "7");
        assert_eq!(
            created.external_url,
            "https://gitlab.example/acme/backend/-/issues/7"
        );
    }

    #[test]
    fn parse_created_rejects_non_http_scheme_url() {
        let body = r#"{"number":1,"html_url":"javascript:alert(1)"}"#;
        let err = parse_created(IntegrationKind::GitHub, body).unwrap_err();
        assert!(err.to_string().contains("http"));
    }

    #[test]
    fn parse_created_accepts_https_url() {
        let body = r#"{"number":1,"html_url":"https://example.com/issues/1"}"#;
        assert!(parse_created(IntegrationKind::GitHub, body).is_ok());
    }

    #[test]
    fn capped_title_truncates_long_titles() {
        let long = "x".repeat(MAX_TITLE + 50);
        let capped = capped_title(&long);
        assert_eq!(capped.chars().count(), MAX_TITLE);
    }

    #[test]
    fn capped_title_leaves_short_titles_untouched() {
        let short = "a short title";
        assert_eq!(capped_title(short), short);
    }

    #[test]
    fn capped_title_replaces_newlines_and_control_chars() {
        assert_eq!(
            capped_title("Boom\r\n@someone\tgot\u{1b}[31m\u{7f}x"),
            "Boom  @someone got [31m x"
        );
    }

    /// Accepts one connection, reads the full request (headers + Content-Length
    /// body) so callers can assert on exactly what was sent, writes back the
    /// canned response, then returns the raw captured request bytes.
    async fn respond_once(listener: tokio::net::TcpListener, response: Vec<u8>) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.expect("accept loopback conn");
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(headers_end) = find_headers_end(&buf) {
                let content_length = parse_content_length(&buf[..headers_end]).unwrap_or(0);
                if buf.len() >= headers_end + content_length {
                    break;
                }
            }
        }
        socket
            .write_all(&response)
            .await
            .expect("write canned response");
        let _ = socket.shutdown().await;
        buf
    }

    fn find_headers_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
    }

    fn parse_content_length(headers: &[u8]) -> Option<usize> {
        let text = std::str::from_utf8(headers).ok()?;
        text.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
    }

    /// A parsed HTTP/1.1 request, used by the round-trip tests to assert on
    /// exactly what `create_issue` sent (method, path, headers, JSON body).
    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        }
    }

    fn parse_request(raw: &[u8]) -> CapturedRequest {
        let headers_end = find_headers_end(raw).expect("request should have terminated headers");
        let head = std::str::from_utf8(&raw[..headers_end]).expect("headers should be utf8");
        let body = String::from_utf8_lossy(&raw[headers_end..]).into_owned();

        let mut lines = head.split("\r\n");
        let mut request_line = lines.next().unwrap_or_default().split_whitespace();
        let method = request_line.next().unwrap_or_default().to_string();
        let path = request_line.next().unwrap_or_default().to_string();

        let headers = lines
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();

        CapturedRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn http_response(body: &str) -> Vec<u8> {
        http_response_with_status("201 Created", body)
    }

    fn http_response_with_status(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    async fn create_against(status: &str, body: &str) -> TrackerError {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(respond_once(
            listener,
            http_response_with_status(status, body),
        ));

        let target = TrackerTarget {
            base_url: format!("http://{addr}"),
            owner: Some("acme".into()),
            repo: Some("backend".into()),
            gitlab_path: None,
        };
        create_issue(
            &reqwest::Client::new(),
            IntegrationKind::GitHub,
            &target,
            "tok",
            &NewExternalIssue {
                title: "Boom",
                body: "see stackpit",
            },
        )
        .await
        .expect_err("a non-2xx status must not yield an issue")
    }

    // The split the callers key on: a 4xx is the caller's to fix, a 5xx is not.
    #[tokio::test]
    async fn a_client_error_is_rejected_and_a_server_error_is_unavailable() {
        let rejected = create_against("422 Unprocessable Entity", r#"{"message":"secret"}"#).await;
        assert!(
            matches!(rejected, TrackerError::Rejected(s) if s.as_u16() == 422),
            "got {rejected:?}"
        );
        // A 4xx body can reflect submitted input; it must not travel with the error.
        assert!(!rejected.to_string().contains("secret"));

        let unavailable = create_against("503 Service Unavailable", "{}").await;
        assert!(
            matches!(unavailable, TrackerError::Unavailable(_)),
            "got {unavailable:?}"
        );
    }

    #[tokio::test]
    async fn create_issue_round_trip_github() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");
        let body = r#"{"number":42,"html_url":"https://github.com/acme/backend/issues/42"}"#;
        let responder = tokio::spawn(respond_once(listener, http_response(body)));

        let target = TrackerTarget {
            base_url: format!("http://{addr}"),
            owner: Some("acme".into()),
            repo: Some("backend".into()),
            gitlab_path: None,
        };
        let client = reqwest::Client::new();
        let created = create_issue(
            &client,
            IntegrationKind::GitHub,
            &target,
            "tok",
            &NewExternalIssue {
                title: "Boom\nmore",
                body: "see stackpit",
            },
        )
        .await
        .expect("create_issue should succeed against the loopback server");

        assert_eq!(created.external_id, "42");
        assert_eq!(
            created.external_url,
            "https://github.com/acme/backend/issues/42"
        );

        let raw_request = responder.await.expect("responder task should not panic");
        let request = parse_request(&raw_request);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/repos/acme/backend/issues");
        assert_eq!(request.header("authorization"), Some("token tok"));
        assert_eq!(request.header("user-agent"), Some("stackpit"));
        let sent: serde_json::Value =
            serde_json::from_str(&request.body).expect("request body should be JSON");
        assert_eq!(sent["title"], "Boom more");
        assert_eq!(sent["body"], "see stackpit");
    }

    #[tokio::test]
    async fn create_issue_round_trip_gitlab() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");
        let body = r#"{"iid":7,"web_url":"https://gitlab.example/acme/backend/-/issues/7"}"#;
        let responder = tokio::spawn(respond_once(listener, http_response(body)));

        let target = TrackerTarget {
            base_url: format!("http://{addr}"),
            owner: None,
            repo: None,
            gitlab_path: Some("acme%2Fgroup%2Fbackend".into()),
        };
        let client = reqwest::Client::new();
        let created = create_issue(
            &client,
            IntegrationKind::GitLab,
            &target,
            "tok",
            &NewExternalIssue {
                title: "Boom",
                body: "see stackpit",
            },
        )
        .await
        .expect("create_issue should succeed against the loopback server");

        assert_eq!(created.external_id, "7");
        assert_eq!(
            created.external_url,
            "https://gitlab.example/acme/backend/-/issues/7"
        );

        let raw_request = responder.await.expect("responder task should not panic");
        let request = parse_request(&raw_request);
        assert_eq!(request.method, "POST");
        // The encoding must survive reqwest intact - a decoded `/` addresses a different project.
        assert_eq!(
            request.path,
            "/api/v4/projects/acme%2Fgroup%2Fbackend/issues"
        );
        assert_eq!(request.header("private-token"), Some("tok"));
        let sent: serde_json::Value =
            serde_json::from_str(&request.body).expect("request body should be JSON");
        assert_eq!(sent["title"], "Boom");
        assert_eq!(sent["description"], "see stackpit");
    }

    #[tokio::test]
    async fn read_capped_bails_when_response_exceeds_max() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");
        let big_body = "x".repeat(1000);
        tokio::spawn(respond_once(listener, http_response(&big_body)));

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("send loopback request");

        let result = read_capped(resp, 100).await;
        assert!(result.is_err());
    }
}
