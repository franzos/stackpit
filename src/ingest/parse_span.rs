//! Span payload parsing -> normalized span fields.

use serde_json::Value;

use crate::ingest::envelope::MAX_DURATION_MS;
use crate::ingest::text::{clean_text, clean_text_max};

#[derive(Debug, Clone, PartialEq)]
pub struct SpanFields {
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub op: Option<String>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub duration_ms: Option<i64>,
    /// Absolute epoch milliseconds of the span start. Required for waterfalls.
    pub start_ms: Option<i64>,
}

/// A child span pre-extracted from a transaction payload at envelope-parse
/// time, so the writer flush doesn't decompress and re-parse the payload.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedSpan {
    pub fields: SpanFields,
    /// The child's own timestamp; falls back to the parent event's at flush.
    pub timestamp: Option<i64>,
}

/// Cap on embedded child spans extracted from a single transaction payload.
pub(crate) const MAX_EMBEDDED_SPANS: usize = 1000;

/// Relay's limit on a span op.
pub(crate) const MAX_OP_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 8192;

/// Bound on client timestamps in seconds (year ~5138).
const MAX_TIMESTAMP_SECS: f64 = 1e11;

/// Pull child spans out of an already-parsed transaction payload (capped).
/// Spans without a `span_id` are skipped: they can't be deduplicated.
pub fn extract_embedded_spans_from_value(json: &Value) -> Vec<EmbeddedSpan> {
    let Some(spans) = json.get("spans").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    if spans.len() > MAX_EMBEDDED_SPANS {
        tracing::warn!(
            span_count = spans.len(),
            "transaction has more than {MAX_EMBEDDED_SPANS} child spans; capping"
        );
    }
    spans
        .iter()
        .take(MAX_EMBEDDED_SPANS)
        .filter_map(|child| {
            let fields = extract_span_fields_from_value(child);
            fields.span_id.as_ref()?;
            Some(EmbeddedSpan {
                timestamp: child
                    .get("timestamp")
                    .and_then(timestamp_secs)
                    .map(|f| f.round() as i64),
                fields,
            })
        })
        .collect()
}

/// Map OTEL SpanStatusCode to string. The spec defines only three values:
/// 0 = UNSET, 1 = OK, 2 = ERROR.
fn span_status_from_code(code: u64) -> String {
    match code {
        0 => "ok",
        1 => "ok",
        2 => "internal_error",
        _ => "unknown",
    }
    .to_string()
}

/// Decode a (possibly zstd-compressed) span payload and extract its fields.
pub fn extract_span_fields(payload: &[u8]) -> SpanFields {
    let json: Option<Value> = zstd::decode_all(payload)
        .ok()
        .or_else(|| Some(payload.to_vec()))
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());

    match json {
        Some(v) => extract_span_fields_from_value(&v),
        None => SpanFields {
            span_id: None,
            trace_id: None,
            parent_span_id: None,
            op: None,
            description: None,
            status: None,
            duration_ms: None,
            start_ms: None,
        },
    }
}

/// Seconds since the epoch from either form the SDKs send: a float, or an
/// RFC 3339 string (sentry-native). `None` outside ±[`MAX_TIMESTAMP_SECS`].
pub(crate) fn timestamp_secs(v: &Value) -> Option<f64> {
    let secs = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.timestamp_micros() as f64 / 1_000_000.0),
        _ => None,
    };
    secs.filter(|s| s.abs() < MAX_TIMESTAMP_SECS)
}

/// Extract span fields from an already-parsed JSON object (standalone span or
/// an embedded child span of a transaction).
pub(crate) fn extract_span_fields_from_value(v: &Value) -> SpanFields {
    let start_f = v.get("start_timestamp").and_then(timestamp_secs);
    let end_f = v.get("timestamp").and_then(timestamp_secs);

    let duration_ms = match (end_f, start_f) {
        (Some(end), Some(start)) => {
            Some((((end - start) * 1000.0) as i64).clamp(-MAX_DURATION_MS, MAX_DURATION_MS))
        }
        _ => None,
    };
    let start_ms = start_f.map(|s| (s * 1000.0).round() as i64);

    SpanFields {
        span_id: v
            .get("span_id")
            .and_then(|v| v.as_str())
            .and_then(crate::ingest::ids::sanitize_id),
        trace_id: v
            .get("trace_id")
            .or_else(|| {
                v.get("contexts")
                    .and_then(|c| c.get("trace"))
                    .and_then(|t| t.get("trace_id"))
            })
            .and_then(|v| v.as_str())
            .and_then(crate::ingest::ids::sanitize_id),
        parent_span_id: v
            .get("parent_span_id")
            .and_then(|v| v.as_str())
            .and_then(crate::ingest::ids::sanitize_id),
        op: v
            .get("op")
            .and_then(|v| v.as_str())
            .map(|s| clean_text_max(s, MAX_OP_CHARS)),
        description: v
            .get("description")
            .and_then(|v| v.as_str())
            .map(|s| clean_text_max(s, MAX_DESCRIPTION_CHARS)),
        status: v
            .get("status")
            .or_else(|| v.get("data").and_then(|d| d.get("status")))
            .and_then(|v| {
                v.as_str()
                    .map(clean_text)
                    .or_else(|| v.as_u64().map(span_status_from_code))
                    .or_else(|| v.as_i64().map(|code| span_status_from_code(code as u64)))
            }),
        duration_ms,
        start_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rfc3339_span_timestamps_yield_a_duration() {
        let span = json!({
            "span_id": "3622ed28e50b40aa",
            "start_timestamp": "2026-09-18T12:20:36.443124Z",
            "timestamp": "2026-09-18T12:20:36.550913Z"
        });
        let fields = extract_span_fields_from_value(&span);
        assert_eq!(fields.duration_ms, Some(107));
        assert_eq!(fields.start_ms, Some(1789734036443));
    }

    #[test]
    fn span_text_fields_lose_nul_but_keep_their_length() {
        let long = "d".repeat(5000);
        let raw = format!(
            r#"{{"span_id":"3622ed28e50b40aa","op":"http\u0000.client","description":"{long}\u0000","status":"o\u0000k"}}"#
        );
        let span: Value = serde_json::from_str(&raw).unwrap();
        let fields = extract_span_fields_from_value(&span);
        assert_eq!(fields.op.as_deref(), Some("http.client"));
        assert_eq!(fields.description.as_deref(), Some(long.as_str()));
        assert_eq!(fields.status.as_deref(), Some("ok"));

        let clean = json!({"op": "db.query", "description": "SELECT 1", "status": "ok"});
        let fields = extract_span_fields_from_value(&clean);
        assert_eq!(fields.op.as_deref(), Some("db.query"));
        assert_eq!(fields.description.as_deref(), Some("SELECT 1"));
        assert_eq!(fields.status.as_deref(), Some("ok"));
    }

    #[test]
    fn span_text_is_capped() {
        use crate::ingest::text::MAX_TEXT_CHARS;
        let long = "é".repeat(MAX_DESCRIPTION_CHARS + 1);
        let span = json!({"op": long, "description": long, "status": long});
        let fields = extract_span_fields_from_value(&span);
        let chars = |s: Option<String>| s.unwrap().chars().count();
        assert_eq!(chars(fields.op), MAX_OP_CHARS);
        assert_eq!(chars(fields.description), MAX_DESCRIPTION_CHARS);
        assert_eq!(chars(fields.status), MAX_TEXT_CHARS);

        let nested = json!({"data": {"status": long}});
        let fields = extract_span_fields_from_value(&nested);
        assert_eq!(chars(fields.status), MAX_TEXT_CHARS);
    }

    #[test]
    fn huge_start_timestamp_yields_no_start() {
        for start in [json!(1e300), json!(-1e300), json!(1e11), json!(-1e11)] {
            let span = json!({"start_timestamp": start, "timestamp": 1_700_000_000.0});
            let fields = extract_span_fields_from_value(&span);
            assert_eq!(fields.start_ms, None, "{start}");
            assert_eq!(fields.duration_ms, None, "{start}");

            let txn = json!({"transaction": "/t", "start_timestamp": start, "timestamp": 1_700_000_000.0})
                .to_string();
            let mut event = crate::ingest::models::StorableEvent::test_default("t1");
            crate::ingest::envelope::extract_fields_for_test(
                txn.as_bytes(),
                &crate::ingest::models::ItemType::Transaction,
                &mut event,
            );
            assert_eq!(event.start_ms, None, "{start}");
            assert_eq!(event.duration_ms, None, "{start}");
        }

        let span = json!({"start_timestamp": -9e10, "timestamp": 9e10});
        let fields = extract_span_fields_from_value(&span);
        assert_eq!(fields.start_ms, Some(-90_000_000_000_000));
        assert_eq!(fields.duration_ms, Some(MAX_DURATION_MS));
    }

    #[test]
    fn numeric_span_timestamps_still_parse() {
        let span =
            json!({"span_id": "3622ed28e50b40aa", "start_timestamp": 1.0, "timestamp": 1.25});
        let fields = extract_span_fields_from_value(&span);
        assert_eq!(fields.duration_ms, Some(250));
        assert_eq!(fields.start_ms, Some(1000));
    }
}
