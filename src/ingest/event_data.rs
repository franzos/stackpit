//! Extraction helpers for pulling structured data out of raw Sentry JSON
//! payloads. Shared by the api, cli, and html layers.

use crate::domain::{
    Breadcrumb, ContextGroup, ExceptionData, Measurement, RequestInfo, SourceLink, StackFrame,
    SummaryTag, Tag, UserInfo,
};
use crate::forge;
use crate::ingest::lenient::exception_values;
use crate::ingest::sourcemap::{ResolvedFrame, MAX_EVENT_DEBUG_IDS};
use crate::queries::types::ProjectRepo;

/// Core Web Vitals rating from the raw (lowercased) measurement key and numeric
/// value. Units are ms except CLS, which is unitless. Returns None for keys
/// without a standard threshold.
fn vital_rating(key: &str, value: f64) -> Option<&'static str> {
    let bucket = |good: f64, ni: f64| {
        if value <= good {
            "good"
        } else if value <= ni {
            "needs-improvement"
        } else {
            "poor"
        }
    };
    Some(match key {
        "lcp" => bucket(2500.0, 4000.0),
        "fcp" | "fp" => bucket(1800.0, 3000.0),
        "fid" => bucket(100.0, 300.0),
        "inp" => bucket(200.0, 500.0),
        "cls" => bucket(0.1, 0.25),
        "ttfb" => bucket(800.0, 1800.0),
        _ => return None,
    })
}

// Extraction functions

const MAX_EXCEPTIONS: usize = 50;

// Relay's frame hard limit.
const NEWEST_FRAMES: usize = 200;
const OLDEST_FRAMES: usize = 50;

fn shown_exceptions(payload: &serde_json::Value) -> &[serde_json::Value] {
    let all = exception_values(payload);
    &all[all.len().saturating_sub(MAX_EXCEPTIONS)..]
}

/// Frames to show, top of the stack first. SDKs send them oldest first.
fn frames_newest_first(exc: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    let frames = exc
        .get("stacktrace")
        .and_then(|s| s.get("frames"))
        .and_then(|f| f.as_array())
        .map_or(&[][..], Vec::as_slice);
    let (oldest, newest) = if frames.len() > NEWEST_FRAMES + OLDEST_FRAMES {
        (
            &frames[..OLDEST_FRAMES],
            &frames[frames.len() - NEWEST_FRAMES..],
        )
    } else {
        (&[][..], frames)
    };
    newest.iter().rev().chain(oldest.iter().rev())
}

/// Callback that resolves a minified frame using a sourcemap.
/// Takes (debug_id, line, col) and returns a resolved frame if possible.
pub type FrameResolver = dyn Fn(&str, u32, u32) -> Option<ResolvedFrame>;

pub fn extract_exceptions(
    payload: &serde_json::Value,
    commit_sha: Option<&str>,
    repos: &[ProjectRepo],
    resolver: Option<&FrameResolver>,
) -> Vec<ExceptionData> {
    let resolver = resolver.map(|r| (r, build_debug_id_map(payload)));
    let mut result = Vec::new();
    for exc in shown_exceptions(payload) {
        let exc_type = exc
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("Exception")
            .to_string();
        let exc_value = crate::ingest::lenient::lenient_field(exc, "value").unwrap_or_default();

        let mechanism_handled = exc
            .get("mechanism")
            .and_then(|m| m.get("handled"))
            .and_then(|v| v.as_bool());
        let mechanism_type = exc
            .get("mechanism")
            .and_then(|m| m.get("type"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut frames = Vec::new();
        for frame in frames_newest_first(exc) {
            let filename = frame_filename(frame).to_string();
            let function = frame
                .get("function")
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>")
                .to_string();
            let lineno = frame.get("lineno").and_then(|v| v.as_u64());
            let colno = frame.get("colno").and_then(|v| v.as_u64());
            let context_line = frame
                .get("context_line")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let pre_context = frame
                .get("pre_context")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let post_context = frame
                .get("post_context")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let in_app = frame
                .get("in_app")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let vars = frame
                .get("vars")
                .and_then(|v| v.as_object())
                .map(|obj| {
                    obj.iter()
                        .map(|(k, v)| {
                            let val = match v {
                                serde_json::Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            (k.clone(), val)
                        })
                        .collect()
                })
                .unwrap_or_default();

            let (
                mut filename,
                mut function,
                mut lineno,
                mut colno,
                mut context_line,
                mut pre_context,
                mut post_context,
            ) = (
                filename,
                function,
                lineno,
                colno,
                context_line,
                pre_context,
                post_context,
            );

            if context_line.is_none() {
                if let Some((resolver, debug_map)) = &resolver {
                    if let Some(resolved) =
                        try_resolve_with_debug_meta(debug_map, &filename, lineno, colno, *resolver)
                    {
                        filename = resolved.filename;
                        if let Some(f) = resolved.function {
                            function = f;
                        }
                        lineno = Some(resolved.lineno as u64);
                        colno = Some(resolved.colno as u64);
                        context_line = resolved.context_line;
                        pre_context = resolved.pre_context;
                        post_context = resolved.post_context;
                    }
                }
            }

            let source_links = match (commit_sha, lineno) {
                (Some(sha), Some(ln)) => select_repos_for_frame(repos, &filename)
                    .into_iter()
                    .filter_map(|repo| {
                        let ft = forge::ForgeType::from_tag(repo.effective_forge_type());
                        let (_, hostname) = forge::detect_forge(&repo.repo_url);
                        let url = forge::source_url(
                            &ft,
                            &repo.repo_url,
                            repo.url_template.as_deref(),
                            sha,
                            &filename,
                            ln,
                        )?;
                        // Only allow http/https.
                        if !url.starts_with("http://") && !url.starts_with("https://") {
                            return None;
                        }
                        Some(SourceLink {
                            label: forge::label_from_hostname(&hostname),
                            url,
                        })
                    })
                    .collect(),
                _ => Vec::new(),
            };

            frames.push(StackFrame {
                filename,
                function,
                lineno,
                colno,
                context_line,
                pre_context,
                post_context,
                in_app,
                vars,
                source_links,
            });
        }

        result.push(ExceptionData {
            exc_type,
            exc_value,
            mechanism_handled,
            mechanism_type,
            frames,
        });
    }

    result
}

/// Repos whose source links apply to a frame, matched on filename prefix.
///
/// Once any repo in the project sets a prefix, prefix-less repos stop matching.
fn select_repos_for_frame<'a>(repos: &'a [ProjectRepo], filename: &str) -> Vec<&'a ProjectRepo> {
    let any_prefixed = repos.iter().any(|r| {
        r.stack_path_prefix
            .as_deref()
            .is_some_and(|p| !p.is_empty())
    });

    if !any_prefixed {
        return repos.iter().collect();
    }

    repos
        .iter()
        .filter(|r| {
            r.stack_path_prefix
                .as_deref()
                .is_some_and(|p| !p.is_empty() && filename.starts_with(p))
        })
        .collect()
}

/// Build a readable message for an `xhr`/`fetch` breadcrumb that carries none.
///
/// Browser SDKs put the request in `data` and leave `message` empty, so the
/// message column renders blank for every network crumb. Degrades gracefully:
/// any of method, url and status may be missing.
fn synth_http_message(category: &str, data: Option<&serde_json::Value>) -> Option<String> {
    if category != "xhr" && category != "fetch" {
        return None;
    }
    let data = data?;
    let method = data.get("method").and_then(|v| v.as_str());
    let url = data.get("url").and_then(|v| v.as_str());
    // SDKs send the status as a number or a string depending on the integration.
    let status = data
        .get("status_code")
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string))
        })
        .filter(|s| !s.is_empty());

    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = method.filter(|s| !s.is_empty()) {
        parts.push(m.to_string());
    }
    if let Some(u) = url.filter(|s| !s.is_empty()) {
        parts.push(u.to_string());
    }
    if let Some(s) = status {
        parts.push(format!("[{s}]"));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

pub fn extract_breadcrumbs(payload: &serde_json::Value) -> Vec<Breadcrumb> {
    // SDKs send breadcrumbs as a top-level array; the Sentry store API nests
    // them under `breadcrumbs.values`. Accept both.
    let values = match payload.get("breadcrumbs").and_then(|b| {
        b.as_array()
            .or_else(|| b.get("values").and_then(|v| v.as_array()))
    }) {
        Some(arr) => arr,
        None => return Vec::new(),
    };

    values
        .iter()
        .map(|crumb| {
            // SDKs send the crumb time as either epoch seconds (float) or an
            // RFC 3339 string. Render both as HH:MM:SS; drop missing/zero
            // stamps to empty rather than showing a bogus 00:00:00.
            let timestamp = crumb
                .get("timestamp")
                .and_then(|v| v.as_f64())
                .filter(|t| *t > 0.0)
                .and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0))
                .or_else(|| {
                    crumb
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                })
                .map(|dt| dt.format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let level = crumb
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("info")
                .to_string();
            let category = crumb
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let message = crumb
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| synth_http_message(&category, crumb.get("data")))
                .unwrap_or_default();
            let data = crumb
                .get("data")
                .filter(|v| v.is_object() || v.is_array())
                .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
                .unwrap_or_default();

            Breadcrumb {
                timestamp,
                level,
                category,
                message,
                data,
            }
        })
        .collect()
}

pub fn extract_tags(payload: &serde_json::Value) -> Vec<Tag> {
    let tags = match payload.get("tags") {
        Some(v) => v,
        None => return Vec::new(),
    };

    let mut result = Vec::new();
    match tags {
        serde_json::Value::Array(arr) => {
            for pair in arr {
                // SDK format: ["key", "value"]
                if let Some(inner) = pair.as_array() {
                    if inner.len() == 2 {
                        let key = inner[0].as_str().unwrap_or("").to_string();
                        let value = inner[1].as_str().unwrap_or("").to_string();
                        result.push(Tag { key, value });
                    }
                }
                // Sentry API format: {"key": "k", "value": "v"}
                else if let (Some(k), Some(v)) = (
                    pair.get("key").and_then(|v| v.as_str()),
                    pair.get("value").and_then(|v| v.as_str()),
                ) {
                    result.push(Tag {
                        key: k.to_string(),
                        value: v.to_string(),
                    });
                }
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                let fallback = val.to_string();
                let value = val.as_str().unwrap_or(&fallback).to_string();
                result.push(Tag {
                    key: key.clone(),
                    value,
                });
            }
        }
        _ => {}
    }

    result
}

pub fn extract_contexts(payload: &serde_json::Value) -> Vec<ContextGroup> {
    let contexts = match payload.get("contexts").and_then(|c| c.as_object()) {
        Some(obj) => obj,
        None => return Vec::new(),
    };

    contexts
        .iter()
        .map(|(name, ctx)| {
            let entries = if let Some(obj) = ctx.as_object() {
                obj.iter()
                    .map(|(key, val)| {
                        let v = match val {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        (key.clone(), v)
                    })
                    .collect()
            } else {
                vec![("value".to_string(), ctx.to_string())]
            };
            ContextGroup {
                name: name.clone(),
                entries,
            }
        })
        .collect()
}

pub fn extract_request(payload: &serde_json::Value) -> Option<RequestInfo> {
    let request = payload.get("request").and_then(|r| r.as_object())?;

    let method = request
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let url = request
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let mut headers = Vec::new();
    if let Some(h) = request.get("headers") {
        match h {
            serde_json::Value::Object(map) => {
                for (key, val) in map {
                    let fallback = val.to_string();
                    let v = val.as_str().unwrap_or(&fallback).to_string();
                    headers.push((key.clone(), v));
                }
            }
            serde_json::Value::Array(arr) => {
                for pair in arr {
                    if let Some(inner) = pair.as_array() {
                        if inner.len() == 2 {
                            let key = inner[0].as_str().unwrap_or("").to_string();
                            let val = inner[1].as_str().unwrap_or("").to_string();
                            headers.push((key, val));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let query_string = request
        .get("query_string")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let body = if let Some(data) = request.get("data") {
        if let Some(s) = data.as_str() {
            s.to_string()
        } else {
            serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
        }
    } else {
        String::new()
    };

    let mut env = Vec::new();
    if let Some(obj) = request.get("env").and_then(|v| v.as_object()) {
        for (key, val) in obj {
            let v = match val {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            env.push((key.clone(), v));
        }
    }

    Some(RequestInfo {
        method,
        url,
        headers,
        query_string,
        body,
        env,
    })
}

pub fn extract_user(payload: &serde_json::Value) -> UserInfo {
    let user = match payload.get("user").and_then(|u| u.as_object()) {
        Some(obj) => obj,
        None => return UserInfo::default(),
    };

    UserInfo {
        id: user
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                user.get("id")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
            }),
        email: user
            .get("email")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        username: user
            .get("username")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        ip_address: user
            .get("ip_address")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    }
}

/// Pull the top-level `extra` object into flat key/value pairs. Non-string
/// values are rendered as compact JSON.
pub fn extract_extra(payload: &serde_json::Value) -> Vec<(String, String)> {
    let obj = match payload.get("extra").and_then(|e| e.as_object()) {
        Some(o) => o,
        None => return Vec::new(),
    };

    obj.iter()
        .map(|(key, val)| {
            let v = match val {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (key.clone(), v)
        })
        .collect()
}

/// The distributed-trace id from `contexts.trace.trace_id`, if present.
pub fn extract_trace_id(payload: &serde_json::Value) -> Option<String> {
    payload
        .get("contexts")
        .and_then(|c| c.get("trace"))
        .and_then(|t| t.get("trace_id"))
        .and_then(|v| v.as_str())
        .and_then(crate::ingest::ids::sanitize_id)
}

/// Format a metric number: integer when whole, else up to 3 decimals with
/// trailing zeros trimmed.
fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        let s = format!("{n:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Pull web-vital measurements out of a transaction payload. Each metric is
/// `{value, unit}`; known vitals are ordered first, the rest alphabetically.
pub fn extract_measurements(payload: &serde_json::Value) -> Vec<Measurement> {
    const KNOWN_ORDER: &[&str] = &["lcp", "fcp", "fid", "inp", "cls", "ttfb", "fp", "duration"];

    let obj = match payload.get("measurements").and_then(|m| m.as_object()) {
        Some(o) if !o.is_empty() => o,
        _ => return Vec::new(),
    };

    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort_by(|a, b| {
        let rank = |k: &str| KNOWN_ORDER.iter().position(|x| *x == k);
        match (rank(a), rank(b)) {
            (Some(ra), Some(rb)) => ra.cmp(&rb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });

    keys.into_iter()
        .filter_map(|key| {
            let metric = obj.get(key)?;
            let value = metric.get("value").and_then(|v| v.as_f64())?;
            let unit = metric.get("unit").and_then(|u| u.as_str()).unwrap_or("");
            let formatted = match unit {
                "millisecond" => format!("{} ms", fmt_num(value)),
                "second" => format!("{} s", fmt_num(value)),
                "byte" => format!("{} B", fmt_num(value)),
                "" => fmt_num(value),
                other => format!("{} {other}", fmt_num(value)),
            };
            Some(Measurement {
                rating: vital_rating(&key.to_lowercase(), value),
                label: key.to_uppercase(),
                value: formatted,
            })
        })
        .collect()
}

pub fn extract_summary_tags(tags: &[Tag], _contexts: &[ContextGroup]) -> Vec<SummaryTag> {
    tags.iter()
        .filter(|t| !t.value.is_empty())
        .map(|t| SummaryTag {
            label: t.key.clone(),
            value: t.value.clone(),
        })
        .collect()
}

// Sourcemap resolution helpers

/// Filename of a raw frame as rendered and as matched against `debug_meta`.
fn frame_filename(frame: &serde_json::Value) -> &str {
    frame
        .get("filename")
        .or_else(|| frame.get("abs_path"))
        .and_then(|v| v.as_str())
        .unwrap_or("<unknown>")
}

/// Whether a `debug_meta` image applies to a frame. Empty strings match nothing.
fn image_matches(code_file: &str, filename: &str) -> bool {
    !code_file.is_empty()
        && !filename.is_empty()
        && (filename == code_file || code_file.ends_with(filename) || filename.ends_with(code_file))
}

/// Debug ids the resolver can ask for while rendering `payload`'s exceptions,
/// in the order it asks (top of each stack first), deduped.
pub(crate) fn needed_debug_ids(payload: &serde_json::Value) -> Vec<String> {
    use crate::ingest::sourcemap::is_plausible_debug_id;

    let images = build_debug_id_map(payload);
    if images.is_empty() {
        return Vec::new();
    }

    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for frame in shown_exceptions(payload)
        .iter()
        .flat_map(frames_newest_first)
    {
        let resolvable = !frame.get("context_line").is_some_and(|v| v.is_string())
            && frame.get("lineno").and_then(|v| v.as_u64()).is_some();
        if !resolvable {
            continue;
        }
        let filename = frame_filename(frame);
        let matched = images
            .iter()
            .filter(|(code_file, _)| image_matches(code_file, filename));
        let fallback = (images.len() == 1).then(|| &images[0]);
        for (_, debug_id) in matched.chain(fallback) {
            if !is_plausible_debug_id(debug_id) || !seen.insert(debug_id.as_str()) {
                continue;
            }
            ids.push(debug_id.clone());
        }
    }
    ids
}

/// Build a debug_id lookup from the event's `debug_meta.images` array.
/// Maps code_file (abs URL) → debug_id, at most [`MAX_EVENT_DEBUG_IDS`] entries.
fn build_debug_id_map(payload: &serde_json::Value) -> Vec<(String, String)> {
    let images = match payload
        .get("debug_meta")
        .and_then(|dm| dm.get("images"))
        .and_then(|i| i.as_array())
    {
        Some(arr) => arr,
        None => return Vec::new(),
    };

    images
        .iter()
        .filter_map(|img| {
            let img_type = img.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if img_type != "sourcemap" {
                return None;
            }
            let code_file = img.get("code_file").and_then(|v| v.as_str())?;
            let debug_id = img.get("debug_id").and_then(|v| v.as_str())?;
            Some((code_file.to_string(), debug_id.to_lowercase()))
        })
        .take(MAX_EVENT_DEBUG_IDS)
        .collect()
}

/// Try to resolve a frame by matching its filename against debug_meta images.
fn try_resolve_with_debug_meta(
    debug_map: &[(String, String)],
    filename: &str,
    lineno: Option<u64>,
    colno: Option<u64>,
    resolver: &FrameResolver,
) -> Option<ResolvedFrame> {
    let (line, col) = match (lineno, colno) {
        (Some(l), Some(c)) => (l as u32, c as u32),
        (Some(l), None) => (l as u32, 0),
        _ => return None,
    };

    for (code_file, debug_id) in debug_map {
        if image_matches(code_file, filename) {
            if let Some(resolved) = resolver(debug_id, line, col) {
                return Some(resolved);
            }
        }
    }

    // Single sourcemap: use it (common for single-bundle apps).
    if let [(_, debug_id)] = debug_map {
        return resolver(debug_id, line, col);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repo(id: i64, url: &str, prefix: Option<&str>) -> ProjectRepo {
        ProjectRepo {
            id,
            project_id: 1,
            repo_url: url.into(),
            forge_type: "github".into(),
            forge_type_override: None,
            url_template: None,
            stack_path_prefix: prefix.map(String::from),
        }
    }

    fn picked(repos: &[ProjectRepo], filename: &str) -> Vec<i64> {
        select_repos_for_frame(repos, filename)
            .iter()
            .map(|r| r.id)
            .collect()
    }

    #[test]
    fn single_repo_matches_everything_until_it_carries_a_prefix() {
        let one = vec![repo(1, "https://github.com/acme/api", None)];
        assert_eq!(picked(&one, "src/main.rs"), vec![1]);
        assert_eq!(picked(&one, "anything/at/all.py"), vec![1]);

        let one_prefixed = vec![repo(
            1,
            "https://github.com/acme/api",
            Some("services/api/"),
        )];
        assert_eq!(picked(&one_prefixed, "services/api/main.rs"), vec![1]);
        assert!(
            picked(&one_prefixed, "tools/gen.sh").is_empty(),
            "a prefix filters a single-repo project too; there is no repo-count carve-out"
        );
    }

    #[test]
    fn multi_repo_without_prefixes_keeps_the_fan_out() {
        let repos = vec![
            repo(1, "https://github.com/acme/api", None),
            repo(2, "https://github.com/acme/web", None),
        ];
        assert_eq!(picked(&repos, "src/main.rs"), vec![1, 2]);
    }

    #[test]
    fn multi_repo_all_prefixed_picks_only_the_matching_one() {
        let repos = vec![
            repo(1, "https://github.com/acme/api", Some("services/api/")),
            repo(2, "https://github.com/acme/web", Some("apps/web/")),
        ];
        assert_eq!(picked(&repos, "services/api/handlers.rs"), vec![1]);
        assert_eq!(picked(&repos, "apps/web/index.ts"), vec![2]);
        assert!(picked(&repos, "tools/gen.sh").is_empty());
    }

    #[test]
    fn one_prefix_switches_the_whole_project_into_prefix_matching() {
        let repos = vec![
            repo(1, "https://github.com/acme/api", Some("services/api/")),
            repo(2, "https://github.com/acme/web", None),
        ];
        assert_eq!(picked(&repos, "services/api/handlers.rs"), vec![1]);
        assert!(
            picked(&repos, "apps/web/index.ts").is_empty(),
            "a prefix-less repo must not match once any repo carries a prefix"
        );
    }

    // A cleared form field leaves an empty string, not NULL.
    #[test]
    fn an_empty_prefix_is_not_a_prefix() {
        let repos = vec![
            repo(1, "https://github.com/acme/api", Some("")),
            repo(2, "https://github.com/acme/web", None),
        ];
        assert_eq!(picked(&repos, "anything.rs"), vec![1, 2]);
    }

    #[test]
    fn fmt_num_formats() {
        assert_eq!(fmt_num(3035.0), "3035");
        assert_eq!(fmt_num(0.349), "0.349");
        assert_eq!(fmt_num(98.0), "98");
    }

    #[test]
    fn extract_measurements_sample() {
        let payload = json!({"measurements": {
            "duration": {"value": 3035, "unit": "millisecond"},
            "lcp": {"value": 1116, "unit": "millisecond"},
            "cls": {"value": 0.349, "unit": ""},
            "ttfb": {"value": 188, "unit": "millisecond"},
            "fid": {"value": 98, "unit": "millisecond"},
            "fcp": {"value": 2183, "unit": "millisecond"},
            "fp": {"value": 2447, "unit": "millisecond"},
        }});
        let m = extract_measurements(&payload);
        let by_label: std::collections::HashMap<_, _> = m
            .iter()
            .map(|x| (x.label.as_str(), x.value.as_str()))
            .collect();
        assert_eq!(by_label["LCP"], "1116 ms");
        assert_eq!(by_label["CLS"], "0.349");
        assert_eq!(by_label["DURATION"], "3035 ms");
        assert_eq!(by_label["FID"], "98 ms");

        // Known vitals come first in fixed order: lcp, fcp, fid, cls, ttfb, fp, duration.
        let labels: Vec<&str> = m.iter().map(|x| x.label.as_str()).collect();
        let lcp = labels.iter().position(|l| *l == "LCP").unwrap();
        let ttfb = labels.iter().position(|l| *l == "TTFB").unwrap();
        let duration = labels.iter().position(|l| *l == "DURATION").unwrap();
        assert!(lcp < ttfb, "lcp before ttfb: {labels:?}");
        assert!(ttfb < duration, "ttfb before duration: {labels:?}");
    }

    #[test]
    fn extract_measurements_empty() {
        assert!(extract_measurements(&json!({})).is_empty());
        assert!(extract_measurements(&json!({"measurements": {}})).is_empty());
    }

    #[test]
    fn extract_measurements_unknown_unit() {
        let payload = json!({"measurements": {
            "frames_total": {"value": 42, "unit": "frame"},
        }});
        let m = extract_measurements(&payload);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].label, "FRAMES_TOTAL");
        assert_eq!(m[0].value, "42 frame");
    }

    // Browser SDKs leave `message` empty on network crumbs and put the request
    // in `data`, so the message column rendered blank for every one of them.
    // The existing react-SDK fixture above has a populated `message`, so it does
    // not exercise this path.
    #[test]
    fn xhr_crumb_without_a_message_gets_one_synthesised() {
        let payload = json!({
            "breadcrumbs": [{
                "category": "xhr",
                "level": "info",
                "message": "",
                "data": {"method": "GET", "url": "https://api.example.com/v1/things", "status_code": 200}
            }]
        });
        let crumbs = extract_breadcrumbs(&payload);
        assert_eq!(crumbs.len(), 1);
        assert_eq!(
            crumbs[0].message,
            "GET https://api.example.com/v1/things [200]"
        );
    }

    #[test]
    fn synthesised_crumb_message_degrades_when_pieces_are_missing() {
        let one = |data: serde_json::Value| {
            let payload = json!({"breadcrumbs": [{"category": "fetch", "data": data}]});
            extract_breadcrumbs(&payload).remove(0).message
        };
        assert_eq!(one(json!({"url": "/a"})), "/a");
        assert_eq!(one(json!({"method": "POST"})), "POST");
        // Some integrations send the status as a string.
        assert_eq!(one(json!({"url": "/a", "status_code": "500"})), "/a [500]");
        // Nothing usable stays empty rather than rendering stray brackets.
        assert_eq!(one(json!({})), "");
        assert_eq!(one(json!({"url": "", "method": ""})), "");
    }

    #[test]
    fn synthesis_only_touches_http_crumbs_with_an_empty_message() {
        // A real message is never overwritten.
        let kept = json!({"breadcrumbs": [{
            "category": "xhr",
            "message": "PATCH /a/messages",
            "data": {"method": "PATCH", "url": "/a/messages/1"}
        }]});
        assert_eq!(extract_breadcrumbs(&kept)[0].message, "PATCH /a/messages");

        // A non-http category with an empty message stays empty.
        let other = json!({"breadcrumbs": [{
            "category": "ui.click",
            "message": "",
            "data": {"method": "GET", "url": "/a"}
        }]});
        assert_eq!(extract_breadcrumbs(&other)[0].message, "");
    }

    #[test]
    fn extracts_react_sdk_toplevel_shape() {
        // Real sentry.javascript.react v10 payload: breadcrumbs/user/extra at
        // the top level, trace under contexts.trace.
        let payload = json!({
            "breadcrumbs": [{
                "category": "xhr",
                "type": "http",
                "level": "warning",
                "timestamp": 1783716945.421_f64,
                "message": "PATCH /a/messages",
                "data": {"method": "PATCH", "status_code": 400, "url": "/a/messages/1"}
            }],
            "user": {"id": "6abc1d7a", "username": "18b72e6c0c7003e7"},
            "extra": {
                "data": "Json deserialize error: missing field is_spam",
                "method": "patch",
                "status": 400,
                "url": "/a/messages/1"
            },
            "contexts": {"trace": {"span_id": "be5c5c824c2e3afb", "trace_id": "89a619addb7a415ab0c69e6a9d84ca6e"}}
        });

        let crumbs = extract_breadcrumbs(&payload);
        assert_eq!(crumbs.len(), 1);
        assert_eq!(crumbs[0].category, "xhr");
        assert_eq!(crumbs[0].level, "warning");
        assert_eq!(crumbs[0].message, "PATCH /a/messages");
        assert!(crumbs[0].data.contains("status_code"));
        assert!(!crumbs[0].timestamp.is_empty());

        let user = extract_user(&payload);
        assert_eq!(user.id.as_deref(), Some("6abc1d7a"));
        assert_eq!(user.username.as_deref(), Some("18b72e6c0c7003e7"));

        let extra = extract_extra(&payload);
        let by_key: std::collections::HashMap<_, _> = extra
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(by_key["method"], "patch");
        assert_eq!(by_key["status"], "400");
        assert_eq!(
            by_key["data"],
            "Json deserialize error: missing field is_spam"
        );

        assert_eq!(
            extract_trace_id(&payload).as_deref(),
            Some("89a619addb7a415ab0c69e6a9d84ca6e")
        );
    }

    #[test]
    fn breadcrumbs_store_api_nested_shape() {
        let payload = json!({"breadcrumbs": {"values": [{"category": "nav", "message": "go"}]}});
        let crumbs = extract_breadcrumbs(&payload);
        assert_eq!(crumbs.len(), 1);
        assert_eq!(crumbs[0].category, "nav");
    }

    #[test]
    fn missing_breadcrumb_level_is_info() {
        let payload = json!({"breadcrumbs": [
            {"message": "absent"},
            {"message": "null", "level": null},
            {"message": "set", "level": "error"},
        ]});
        let levels: Vec<_> = extract_breadcrumbs(&payload)
            .into_iter()
            .map(|c| c.level)
            .collect();
        assert_eq!(levels, ["info", "info", "error"]);
    }

    #[test]
    fn breadcrumb_timestamp_epoch_iso_and_missing() {
        let payload = json!({"breadcrumbs": [
            {"timestamp": 1_784_405_627.0, "category": "epoch"},
            {"timestamp": "2026-07-18T20:13:47.482Z", "category": "iso"},
            {"timestamp": 0, "category": "zero"},
            {"category": "absent"},
        ]});
        let crumbs = extract_breadcrumbs(&payload);
        // Epoch seconds render as time-of-day, not a bogus 00:00:00.
        assert_eq!(crumbs[0].timestamp, "20:13:47");
        // RFC 3339 strings are parsed rather than passed through verbatim.
        assert_eq!(crumbs[1].timestamp, "20:13:47");
        // A zero/absent stamp yields empty, never 00:00:00.
        assert_eq!(crumbs[2].timestamp, "");
        assert_eq!(crumbs[3].timestamp, "");
    }

    #[test]
    fn extract_extra_and_trace_absent() {
        assert!(extract_extra(&json!({})).is_empty());
        assert!(extract_trace_id(&json!({"contexts": {}})).is_none());
    }

    #[test]
    fn extract_measurements_byte_and_second() {
        let payload = json!({"measurements": {
            "memory": {"value": 2048, "unit": "byte"},
            "wait": {"value": 1.5, "unit": "second"},
        }});
        let m = extract_measurements(&payload);
        let by_label: std::collections::HashMap<_, _> = m
            .iter()
            .map(|x| (x.label.as_str(), x.value.as_str()))
            .collect();
        assert_eq!(by_label["MEMORY"], "2048 B");
        assert_eq!(by_label["WAIT"], "1.5 s");
    }

    const A: &str = "aaaaaaaa0001";
    const B: &str = "bbbbbbbb0002";

    fn img(code_file: &str, debug_id: &str) -> serde_json::Value {
        json!({"type": "sourcemap", "code_file": code_file, "debug_id": debug_id})
    }

    fn frame(filename: &str) -> serde_json::Value {
        json!({"filename": filename, "lineno": 1, "colno": 2})
    }

    fn event_with(frames: serde_json::Value, images: serde_json::Value) -> serde_json::Value {
        json!({
            "exception": {"values": [{"type": "E", "stacktrace": {"frames": frames}}]},
            "debug_meta": {"images": images},
        })
    }

    /// Ids the resolver was asked for, and the rendered frame filenames.
    fn resolver_calls(
        payload: &serde_json::Value,
        resolves: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = calls.clone();
        let resolves: Vec<String> = resolves.iter().map(|s| s.to_string()).collect();
        let resolver = move |id: &str, line: u32, _col: u32| {
            recorded.borrow_mut().push(id.to_string());
            resolves.iter().any(|r| r == id).then(|| ResolvedFrame {
                filename: format!("src/{id}.ts"),
                function: None,
                lineno: line,
                colno: 1,
                context_line: Some("x".into()),
                pre_context: Vec::new(),
                post_context: Vec::new(),
            })
        };
        let files = extract_exceptions(payload, None, &[], Some(&resolver))
            .into_iter()
            .flat_map(|e| e.frames.into_iter().map(|f| f.filename))
            .collect();
        let calls = calls.borrow().clone();
        (calls, files)
    }

    #[test]
    fn debug_meta_matching_pins_current_behaviour() {
        let both = [A, B];

        let exact = event_with(
            json!([frame("https://x/a.js")]),
            json!([img("https://x/a.js", A), img("https://x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&exact, &both),
            (vec![A.into()], vec![format!("src/{A}.ts")])
        );

        let code_file_longer = event_with(
            json!([frame("a.js")]),
            json!([img("https://x/static/a.js", A), img("https://x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&code_file_longer, &both).0,
            vec![A.to_string()]
        );

        let filename_longer = event_with(
            json!([frame("https://x/static/a.js")]),
            json!([img("static/a.js", A), img("b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&filename_longer, &both).0,
            vec![A.to_string()]
        );

        let single_fallback = event_with(
            json!([frame("other.js")]),
            json!([img("https://x/a.js", A)]),
        );
        assert_eq!(
            resolver_calls(&single_fallback, &both),
            (vec![A.into()], vec![format!("src/{A}.ts")])
        );

        // A matching single image that resolves nothing is asked again by the fallback.
        let single_miss = event_with(json!([frame("a.js")]), json!([img("https://x/a.js", A)]));
        assert_eq!(
            resolver_calls(&single_miss, &[]),
            (vec![A.into(), A.into()], vec!["a.js".into()])
        );

        let no_match = event_with(
            json!([frame("other.js")]),
            json!([img("https://x/a.js", A), img("https://x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&no_match, &both),
            (vec![], vec!["other.js".into()])
        );

        let falls_through = event_with(
            json!([frame("a.js")]),
            json!([img("x/a.js", A), img("y/a.js", B)]),
        );
        assert_eq!(
            resolver_calls(&falls_through, &[B]),
            (vec![A.into(), B.into()], vec![format!("src/{B}.ts")])
        );

        let no_lineno = event_with(
            json!([{"filename": "https://x/a.js", "colno": 2}]),
            json!([img("https://x/a.js", A)]),
        );
        assert_eq!(resolver_calls(&no_lineno, &both).0, Vec::<String>::new());

        let top_first = event_with(
            json!([frame("a.js"), frame("b.js")]),
            json!([img("x/a.js", A), img("x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&top_first, &both).0,
            vec![B.to_string(), A.to_string()]
        );

        let context = event_with(
            json!([
                {"filename": "a.js", "lineno": 1, "context_line": "src"},
                {"filename": "a.js", "lineno": 1, "context_line": null},
            ]),
            json!([img("x/a.js", A)]),
        );
        assert_eq!(resolver_calls(&context, &both).0, vec![A.to_string()]);

        // Images without code_file are not candidates and don't count for the fallback.
        let no_code_file = event_with(
            json!([frame("other.js")]),
            json!([img("x/a.js", A), {"type": "sourcemap", "debug_id": B}]),
        );
        assert_eq!(resolver_calls(&no_code_file, &both).0, vec![A.to_string()]);
    }

    #[test]
    fn bare_array_exception_renders_frames() {
        let payload = json!({
            "exception": [
                {"type": "*errors.errorString", "value": "inner"},
                {"type": "*fmt.wrapError", "value": "outer",
                 "stacktrace": {"frames": [frame("main.go"), frame("handler.go")]}},
            ],
            "debug_meta": {"images": [img("handler.go", A)]},
        });
        let exceptions = extract_exceptions(&payload, None, &[], None);
        assert_eq!(exceptions.len(), 2);
        assert_eq!(exceptions[1].exc_type, "*fmt.wrapError");
        let files: Vec<_> = exceptions[1]
            .frames
            .iter()
            .map(|f| f.filename.as_str())
            .collect();
        assert_eq!(files, ["handler.go", "main.go"]);
        assert_eq!(needed_debug_ids(&payload), vec![A.to_string()]);
    }

    #[test]
    fn empty_filename_matches_no_image() {
        let both = [A, B];

        let empty_filename = event_with(
            json!([frame("")]),
            json!([img("https://x/a.js", A), img("https://x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&empty_filename, &both).0,
            Vec::<String>::new()
        );

        let empty_code_file = event_with(
            json!([frame("a.js")]),
            json!([img("", A), img("https://x/b.js", B)]),
        );
        assert_eq!(
            resolver_calls(&empty_code_file, &both).0,
            Vec::<String>::new()
        );
    }

    fn dedup(ids: Vec<String>) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        ids.into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect()
    }

    #[test]
    fn needed_ids_cover_every_resolver_call() {
        const C: &str = "cccccccc0003";
        const D: &str = "dddddddd0004";
        let multi = json!({
            "exception": {"values": [
                {"stacktrace": {"frames": [
                    frame("https://x/static/a.js"),
                    {"filename": "b.js", "lineno": 3, "context_line": null},
                    {"filename": "c.js", "lineno": 3, "context_line": "kept"},
                    {"filename": "c.js", "colno": 3},
                ]}},
                {"stacktrace": {"frames": [
                    {"abs_path": "https://x/c.js", "lineno": 9},
                    {"filename": null, "abs_path": "https://x/d.js", "lineno": 9},
                    frame("dup/a.js"),
                ]}},
                {"type": "NoStack"},
            ]},
            "debug_meta": {"images": [
                img("static/a.js", A),
                img("https://x/b.js", &B.to_uppercase()),
                img("https://x/c.js", C),
                img("https://x/dup/a.js", D),
                {"type": "sourcemap", "debug_id": "eeeeeeee0005"},
                {"type": "macho", "code_file": "https://x/c.js", "debug_id": "ffffffff0006"},
            ]},
        });
        let single = event_with(
            json!([frame("unrelated.js"), {"filename": "x.js", "lineno": 1, "context_line": null}]),
            json!([img("https://x/a.js", A), {"type": "sourcemap", "debug_id": B}]),
        );
        let odd = event_with(
            json!([
                {"filename": "a.js", "lineno": 1.5},
                {"filename": "b.js", "lineno": "3"},
                {"filename": "c.js", "lineno": -1},
                {"filename": "dup/a.js", "lineno": 2, "context_line": 5},
            ]),
            json!([
                img("x/a.js", A),
                img("x/b.js", B),
                img("x/c.js", C),
                img("x/dup/a.js", D)
            ]),
        );

        for payload in [&multi, &single, &odd] {
            let needed = needed_debug_ids(payload);
            for resolves in [&[][..], &[A, B, C, D][..]] {
                let (calls, _) = resolver_calls(payload, resolves);
                for id in &calls {
                    assert!(
                        needed.contains(id),
                        "{id} asked for but not needed: {needed:?}"
                    );
                }
            }
            assert_eq!(needed, dedup(resolver_calls(payload, &[]).0));
        }
        assert_eq!(needed_debug_ids(&multi), vec![B, A, D, C]);
    }

    #[test]
    fn needed_ids_skip_frames_with_context_line_and_unmatched_images() {
        const C: &str = "cccccccc0003";
        let payload = event_with(
            json!([
                {"filename": "a.js", "lineno": 1, "context_line": "src"},
                frame("b.js"),
                {"filename": "c.js", "colno": 1},
            ]),
            json!([img("x/a.js", A), img("x/b.js", B), img("x/c.js", C)]),
        );
        assert_eq!(needed_debug_ids(&payload), vec![B.to_string()]);
    }

    #[test]
    fn debug_ids_are_capped() {
        let images: Vec<_> = (0..30_000)
            .map(|i| img(&format!("https://x/{i}.js"), &format!("{i:032x}")))
            .collect();
        let payload = event_with(json!([frame(".js")]), json!(images));
        assert_eq!(
            needed_debug_ids(&payload).len(),
            MAX_EVENT_DEBUG_IDS,
            "fan-out must stop at the cap"
        );
    }

    #[test]
    fn debug_images_are_capped() {
        let images: Vec<_> = (0..600)
            .map(|i| img(&format!("https://x/{i}.js"), &format!("{i:032x}")))
            .collect();
        let payload = event_with(
            json!([frame("https://x/511.js"), frame("https://x/512.js")]),
            json!(images),
        );
        let last_kept = vec![format!("{:032x}", 511)];
        assert_eq!(resolver_calls(&payload, &[]).0, last_kept);
        assert_eq!(needed_debug_ids(&payload), last_kept);
    }

    #[test]
    fn long_stack_keeps_200_newest_and_50_oldest() {
        let files = |count: usize| -> Vec<String> {
            let frames: Vec<_> = (0..count).map(|i| frame(&format!("{i}.js"))).collect();
            let payload = event_with(json!(frames), json!([]));
            extract_exceptions(&payload, None, &[], None)
                .remove(0)
                .frames
                .into_iter()
                .map(|f| f.filename)
                .collect()
        };
        let names = |range: std::ops::Range<usize>| range.rev().map(|i| format!("{i}.js"));

        assert_eq!(files(250), names(0..250).collect::<Vec<_>>());
        assert_eq!(
            files(251),
            names(51..251).chain(names(0..50)).collect::<Vec<_>>()
        );
        assert_eq!(
            files(300),
            names(100..300).chain(names(0..50)).collect::<Vec<_>>()
        );

        let images: Vec<_> = (0..300)
            .map(|i| img(&format!("https://x/{i}.js"), &format!("{i:032x}")))
            .collect();
        let frames: Vec<_> = (0..300)
            .map(|i| frame(&format!("https://x/{i}.js")))
            .collect();
        let needed = needed_debug_ids(&event_with(json!(frames), json!(images)));
        assert_eq!(needed.len(), 250);
        assert_eq!(needed[199], format!("{:032x}", 100));
        assert_eq!(needed[200], format!("{:032x}", 49));
    }

    #[test]
    fn only_the_last_50_exceptions_render() {
        let values: Vec<_> = (0..60)
            .map(|i| {
                json!({
                    "type": format!("E{i}"),
                    "stacktrace": {"frames": [frame(&format!("https://x/{i}.js"))]},
                })
            })
            .collect();
        let images: Vec<_> = (0..60)
            .map(|i| img(&format!("https://x/{i}.js"), &format!("{i:032x}")))
            .collect();
        let payload = json!({
            "exception": {"values": values},
            "debug_meta": {"images": images},
        });

        let shown = extract_exceptions(&payload, None, &[], None);
        assert_eq!(shown.len(), 50);
        assert_eq!(shown[0].exc_type, "E10");
        assert_eq!(shown[49].exc_type, "E59");
        let needed = needed_debug_ids(&payload);
        assert_eq!(needed.len(), 50);
        assert_eq!(needed[0], format!("{:032x}", 10));
    }

    #[test]
    fn debug_ids_dedupe_and_skip_junk() {
        let payload = event_with(
            json!([frame("a.js")]),
            json!([
                img("x/a.js", "AAAAAAAA1111"),
                img("y/a.js", "aaaaaaaa1111"),
                img("x/a.js", "x"),
                {"type": "macho", "code_file": "x/a.js", "debug_id": "bbbbbbbb2222"},
                {"type": "sourcemap", "code_file": "x/a.js"},
                img("x/a.js", "cccccccc3333"),
            ]),
        );
        assert_eq!(
            needed_debug_ids(&payload),
            vec!["aaaaaaaa1111".to_string(), "cccccccc3333".to_string()]
        );
    }

    #[test]
    fn no_debug_meta_yields_no_ids() {
        assert!(needed_debug_ids(&json!({"foo": "bar"})).is_empty());
        assert!(needed_debug_ids(&event_with(json!([frame("a.js")]), json!(null))).is_empty());
    }
}
