use crate::notify::NotificationEvent;
use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

pub async fn send(
    client: &reqwest::Client,
    url: &str,
    secret: Option<&str>,
    event: &NotificationEvent,
) -> Result<()> {
    let mut payload = serde_json::json!({
        "trigger": event.trigger.as_str(),
        "project_id": event.project_id,
        "fingerprint": event.fingerprint,
        "title": event.title,
        "level": event.level,
        "environment": event.environment,
        "event_id": event.event_id,
    });

    match &event.trigger {
        crate::notify::NotifyTrigger::ThresholdExceeded {
            rule_id,
            count,
            window_secs,
        } => {
            payload["threshold"] = serde_json::json!({
                "rule_id": rule_id,
                "count": count,
                "window_secs": window_secs,
            });
        }
        crate::notify::NotifyTrigger::Digest => {
            if let Some(ref digest) = event.digest {
                let projects: Vec<serde_json::Value> = digest
                    .projects
                    .iter()
                    .map(|p| {
                        let issues: Vec<serde_json::Value> = p
                            .new_issues
                            .iter()
                            .map(|i| {
                                serde_json::json!({
                                    "fingerprint": i.fingerprint,
                                    "title": i.title,
                                    "level": i.level,
                                    "event_count": i.event_count,
                                    "first_seen": i.first_seen,
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "project_id": p.project_id,
                            "name": p.name,
                            "new_issues": issues,
                            "active_issues_count": p.active_issues_count,
                            "total_events": p.total_events,
                        })
                    })
                    .collect();
                payload["digest"] = serde_json::json!({
                    "period_start": digest.period_start,
                    "period_end": digest.period_end,
                    "projects": projects,
                });
            }
        }
        _ => {}
    }

    let body = serde_json::to_vec(&payload)?;
    let timestamp = chrono::Utc::now().timestamp();

    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("webhook-id", &event.message_id)
        .header("webhook-timestamp", timestamp.to_string());

    if let Some(secret) = secret {
        let key = signing_key(secret)?;
        req = req
            .header(
                "webhook-signature",
                sign_v1(&key, &event.message_id, timestamp, &body),
            )
            .header(
                "X-Stackpit-Signature",
                hex::encode(hmac(secret.as_bytes(), &[&body])),
            );
    } else {
        tracing::warn!(
            "webhook to {} sent without signature — configure a secret for HMAC verification",
            webhook_log_host(url)
        );
    }

    super::send_and_check(req.body(body), "webhook").await
}

/// Standard Webhooks key: a `whsec_` secret is base64; any other secret keys with its raw bytes.
fn signing_key(secret: &str) -> Result<Vec<u8>> {
    match secret.strip_prefix("whsec_") {
        Some(encoded) => STANDARD
            .decode(encoded)
            .ok()
            .filter(|key| !key.is_empty())
            .context("webhook secret starts with whsec_ but no valid base64 key follows"),
        None => Ok(secret.as_bytes().to_vec()),
    }
}

/// `v1,` + base64(HMAC-SHA256(key, "{id}.{timestamp}.{body}")).
fn sign_v1(key: &[u8], message_id: &str, timestamp: i64, body: &[u8]) -> String {
    let content = format!("{message_id}.{timestamp}.");
    format!(
        "v1,{}",
        STANDARD.encode(hmac(key, &[content.as_bytes(), body]))
    )
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().to_vec()
}

/// Host only: for Slack and most webhooks the URL path is the credential.
fn webhook_log_host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unparseable-url".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{sign_v1, signing_key, webhook_log_host};

    const ID: &str = "msg_27UH4WbU6Z5A5EzD8u03UvzRbpk";
    const TS: i64 = 1649367553;
    const BODY: &[u8] = br#"{"email":"test@example.com","username":"test_user"}"#;

    // Vector from the Standard Webhooks reference library (libraries/rust, test_sign).
    #[test]
    fn whsec_secret_matches_the_reference_vector() {
        let key = signing_key("whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD").unwrap();
        assert_eq!(
            sign_v1(&key, ID, TS, BODY),
            "v1,tZ1I4/hDygAJgO5TYxiSd6Sd0kDW6hPenDe+bTa3Kkw="
        );
    }

    // Expected value from Python's hmac/base64 with the UTF-8 bytes of the secret as key.
    #[test]
    fn plain_secret_keys_with_its_raw_bytes() {
        let key = signing_key("my-old-webhook-secret").unwrap();
        assert_eq!(
            sign_v1(&key, ID, TS, BODY),
            "v1,U3Z6NRfHF3qAGys25bIdCYsiaBw8cc+/nz2lQDEfafE="
        );
    }

    #[test]
    fn malformed_whsec_secret_is_refused() {
        assert!(signing_key("whsec_not base64!").is_err());
        assert!(signing_key("whsec_").is_err());
    }

    #[test]
    fn log_host_drops_the_secret_path() {
        assert_eq!(
            webhook_log_host("https://hooks.slack.com/services/T000/B000/XXXXsecret"),
            "hooks.slack.com"
        );
        assert_eq!(webhook_log_host("not a url"), "unparseable-url");
    }
}
