use crate::notify::NotificationEvent;
use anyhow::Result;

/// Escape Slack mrkdwn control characters so attacker-controlled fields (event
/// title, environment, project/issue name) can't inject a `<url|text>` link into
/// an operator's alert channel. `&` must be replaced first to avoid double-escaping.
fn escape_mrkdwn(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn payload(event: &NotificationEvent) -> serde_json::Value {
    let emoji = match event.level.as_deref() {
        Some("fatal") => ":fire:",
        Some("error") => ":red_circle:",
        Some("warning") => ":warning:",
        Some("info") => ":information_source:",
        Some("debug") => ":mag:",
        _ => ":bell:",
    };

    let trigger_text = event.trigger.display_label();

    let title = escape_mrkdwn(event.title.as_deref().unwrap_or("(untitled)"));

    if matches!(event.trigger, crate::notify::NotifyTrigger::Digest) {
        let mut blocks: Vec<serde_json::Value> = vec![serde_json::json!({
            "type": "header",
            "text": {
                "type": "plain_text",
                "text": format!("{emoji} {trigger_text}"),
                "emoji": true,
            }
        })];

        if let Some(ref digest) = event.digest {
            for project in &digest.projects {
                let name = escape_mrkdwn(project.name.as_deref().unwrap_or("Unknown"));
                blocks.push(serde_json::json!({
                    "type": "section",
                    "text": {
                        "type": "mrkdwn",
                        "verbatim": true,
                        "text": format!(
                            "*{}* (project {})\n{} new issues | {} active issues | {} total events",
                            name, project.project_id,
                            project.new_issues.len(), project.active_issues_count, project.total_events
                        ),
                    }
                }));

                for issue in project.new_issues.iter().take(5) {
                    // Backticks stripped so the title can't break out of the code span.
                    let issue_title = escape_mrkdwn(issue.title.as_deref().unwrap_or("(untitled)"))
                        .replace('`', "'");
                    let level = escape_mrkdwn(issue.level.as_deref().unwrap_or("-"));
                    blocks.push(serde_json::json!({
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("  • `{}` [{level}] ({} events)", issue_title, issue.event_count),
                        }
                    }));
                }

                if project.new_issues.len() > 5 {
                    blocks.push(serde_json::json!({
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("  _...and {} more_", project.new_issues.len() - 5),
                        }
                    }));
                }

                blocks.push(serde_json::json!({ "type": "divider" }));
            }
        }

        serde_json::json!({ "blocks": blocks })
    } else {
        serde_json::json!({
            "blocks": [
                {
                    "type": "header",
                    "text": {
                        "type": "plain_text",
                        "text": format!("{emoji} {trigger_text}"),
                        "emoji": true,
                    }
                },
                {
                    "type": "section",
                    "fields": [
                        {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("*Title:*\n{title}"),
                        },
                        {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("*Level:*\n{}", escape_mrkdwn(event.level.as_deref().unwrap_or("-"))),
                        },
                        {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("*Project:*\n{}", event.project_id),
                        },
                        {
                            "type": "mrkdwn",
                            "verbatim": true,
                            "text": format!("*Environment:*\n{}", escape_mrkdwn(event.environment.as_deref().unwrap_or("-"))),
                        },
                    ]
                }
            ]
        })
    }
}

pub async fn send(client: &reqwest::Client, url: &str, event: &NotificationEvent) -> Result<()> {
    let req = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&payload(event));

    super::send_and_check(req, "slack webhook").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{DigestIssue, DigestPayload, DigestProject, NotifyTrigger};
    use serde_json::Value;

    fn event(trigger: NotifyTrigger, digest: Option<DigestPayload>) -> NotificationEvent {
        NotificationEvent {
            trigger,
            project_id: 1,
            fingerprint: "fp".into(),
            title: Some("@here is down".into()),
            level: Some("error".into()),
            environment: Some("production".into()),
            environments: vec!["production".into()],
            event_id: String::new(),
            digest,
            message_id: crate::notify::new_message_id(),
        }
    }

    fn mrkdwn_objects(value: &Value) -> Vec<&Value> {
        let mut found: Vec<&Value> = match value {
            Value::Array(items) => items.iter().flat_map(mrkdwn_objects).collect(),
            Value::Object(map) => map.values().flat_map(mrkdwn_objects).collect(),
            _ => Vec::new(),
        };
        if value["type"] == "mrkdwn" {
            found.push(value);
        }
        found
    }

    fn assert_all_verbatim(payload: &Value, expected: usize) {
        let objects = mrkdwn_objects(payload);
        assert_eq!(objects.len(), expected);
        for object in objects {
            assert_eq!(object["verbatim"], true, "{object}");
        }
    }

    #[test]
    fn issue_payload_is_verbatim() {
        assert_all_verbatim(&payload(&event(NotifyTrigger::NewIssue, None)), 4);
    }

    #[test]
    fn digest_payload_is_verbatim() {
        let issue = DigestIssue {
            fingerprint: "fp".into(),
            title: Some("@here is down".into()),
            level: Some("error".into()),
            event_count: 1,
            first_seen: 0,
        };
        let digest = DigestPayload {
            period_start: 0,
            period_end: 1,
            projects: vec![DigestProject {
                project_id: 1,
                name: Some("@channel".into()),
                new_issues: vec![issue; 6],
                active_issues_count: 6,
                total_events: 6,
            }],
            sample: false,
        };
        // One project line, five issues, and the "and 1 more" line.
        assert_all_verbatim(&payload(&event(NotifyTrigger::Digest, Some(digest))), 7);
    }
}
