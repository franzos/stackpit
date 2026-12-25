use serde::{Deserialize, Serialize};

use crate::ingest::parse_log::ParsedLogEntry;
use crate::ingest::parse_metric::MAX_METRIC_ENTRIES;
use crate::ingest::parse_span::{EmbeddedSpan, SpanFields};

/// Cap on tags stored per event; SDKs can send hundreds.
pub const MAX_TAGS_PER_EVENT: usize = 200;

/// HLL-12 precision: 4096 registers per sketch.
pub const HLL_REGISTER_COUNT: usize = 1 << 12;

/// Event severity level: the five standard Sentry levels plus an Unknown
/// fallback for unrecognized SDK values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
    Fatal,
    Unknown,
}

impl Level {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Fatal => "fatal",
            Self::Unknown => "unknown",
        }
    }

    /// Numeric rank for severity comparisons; higher means more severe.
    /// `Unknown` ranks lowest, so callers gating on severity must special-case it.
    pub fn rank(self) -> usize {
        match self {
            Self::Debug => 0,
            Self::Info => 1,
            Self::Warning => 2,
            Self::Error => 3,
            Self::Fatal => 4,
            Self::Unknown => 0,
        }
    }
}

impl std::str::FromStr for Level {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "debug" => Self::Debug,
            "info" | "log" => Self::Info,
            "warning" | "warn" => Self::Warning,
            "error" => Self::Error,
            "fatal" | "critical" => Self::Fatal,
            _ => Self::Unknown,
        })
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One parsed session occurrence: a single session item or one entry of a
/// `sessions` aggregate. `did` (distinct id) drives user-level crash-free
/// metrics; it's None for identity-less aggregates.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionBucket {
    pub release: String,
    pub environment: String,
    pub started_ts: i64,
    pub total: u64,
    pub crashed: u64,
    pub errored: u64,
    /// Hash of project and session id, set on single-session updates that count as errored.
    pub errored_sid: Option<u64>,
    pub abnormal: u64,
    pub did: Option<String>,
    /// True when this bucket came from a `sessions` aggregate (no per-user
    /// identity); marks crash-free-users as unavailable.
    pub is_aggregate: bool,
}

const ERRORED_SESSIONS_CAP: usize = 10_000;

/// Hashed ids of the sessions most recently counted as errored.
pub type ErroredSessions = parking_lot::Mutex<lru::LruCache<u64, ()>>;

pub fn new_errored_sessions() -> ErroredSessions {
    let cap = std::num::NonZeroUsize::new(ERRORED_SESSIONS_CAP)
        .expect("ERRORED_SESSIONS_CAP is non-zero");
    parking_lot::Mutex::new(lru::LruCache::new(cap))
}

/// SDKs repeat an errored update; only a session's first one keeps its `errored` count.
pub fn count_errored_once(seen: &ErroredSessions, buckets: &mut [SessionBucket]) {
    for bucket in buckets {
        if let Some(sid) = bucket.errored_sid {
            if seen.lock().put(sid, ()).is_some() {
                bucket.errored = 0;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StorableEvent {
    pub event_id: String,
    pub item_type: ItemType,
    pub payload: Vec<u8>,
    /// True once `payload` holds a zstd frame; guards against double-compression on retry.
    pub compressed: bool,
    pub project_id: u64,
    pub public_key: String,
    pub timestamp: i64,
    pub level: Option<Level>,
    pub platform: Option<String>,
    pub release: Option<String>,
    pub environment: Option<String>,
    pub server_name: Option<String>,
    /// Loopback host in `request.url`, or a loopback `user.ip_address`.
    pub from_localhost: bool,
    pub transaction_name: Option<String>,
    pub title: Option<String>,
    /// Set once extraction derived `title`; `enrich_event` then skips its re-parse.
    pub title_checked: bool,
    pub sdk_name: Option<String>,
    pub sdk_version: Option<String>,
    pub fingerprint: Option<String>,
    pub monitor_slug: Option<String>,
    pub session_status: Option<String>,
    pub parent_event_id: Option<String>,
    pub user_identifier: Option<String>,
    pub tags: Vec<(String, String)>,
    pub session_buckets: Vec<SessionBucket>,
    /// Trace this event belongs to (transactions only).
    pub trace_id: Option<String>,
    /// Transaction wall-clock duration in milliseconds.
    pub duration_ms: Option<i64>,
    /// `contexts.trace.op` (transactions only).
    pub trace_op: Option<String>,
    /// `contexts.trace.status`; drives transaction failure classification.
    pub trace_status: Option<String>,
    /// `contexts.trace.span_id`: the transaction's own span, or for an error the
    /// span that was active at capture.
    pub span_id: Option<String>,
    /// `contexts.trace.parent_span_id`; for a transaction this is the calling
    /// app's `http.client` span, which is what stitches a trace across projects.
    pub parent_span_id: Option<String>,
    /// Absolute transaction start in epoch milliseconds, clock-drift corrected.
    pub start_ms: Option<i64>,
    /// Child spans pre-extracted from a transaction payload at parse time;
    /// `None` when the event didn't come through envelope parsing, so the
    /// writer flush falls back to re-parsing the payload.
    pub embedded_spans: Option<Vec<EmbeddedSpan>>,
    /// Pre-extracted fields of a standalone span item; same fallback contract.
    pub span_fields: Option<SpanFields>,
    /// Pre-extracted entries of a log batch item; same fallback contract.
    pub log_entries: Option<Vec<ParsedLogEntry>>,
}

#[derive(Debug, Clone)]
pub struct StorableAttachment {
    pub event_id: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ItemType {
    Event,
    Transaction,
    Session,
    Sessions,
    Attachment,
    ClientReport,
    CheckIn,
    Profile,
    ProfileChunk,
    ReplayEvent,
    ReplayRecording,
    ReplayVideo,
    UserReport,
    Log,
    Span,
    Metric,
    #[default]
    Unknown,
}

/// Default item size limit: 1MB for most types.
pub(crate) const MAX_ITEM_PAYLOAD_BYTES: usize = 1_048_576;

/// Profiles and replay recordings can be much larger.
pub(crate) const MAX_LARGE_ITEM_PAYLOAD_BYTES: usize = 50 * 1_048_576; // 50MB

/// Storage table an item routes to. Keeps the per-variant routing in one
/// exhaustive place so a new `ItemType` forces a routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageBucket {
    Events,
    Spans,
    Metrics,
    Logs,
}

impl ItemType {
    /// Per-item payload size cap. Profiles and replay recordings get the large
    /// limit; everything else the default.
    pub fn max_payload_bytes(&self) -> usize {
        match self {
            Self::Profile | Self::ProfileChunk | Self::ReplayRecording | Self::ReplayVideo => {
                MAX_LARGE_ITEM_PAYLOAD_BYTES
            }
            _ => MAX_ITEM_PAYLOAD_BYTES,
        }
    }

    /// Only error events produce issues; every other item type never gets a fingerprint.
    pub fn can_fingerprint(&self) -> bool {
        matches!(self, Self::Event)
    }

    /// Storage table this item writes to. Exhaustive on purpose: spans, metrics
    /// and logs get dedicated tables, everything else lands in the events table.
    pub fn storage_bucket(&self) -> StorageBucket {
        match self {
            Self::Span => StorageBucket::Spans,
            Self::Metric => StorageBucket::Metrics,
            Self::Log => StorageBucket::Logs,
            Self::Event
            | Self::Transaction
            | Self::Session
            | Self::Sessions
            | Self::Attachment
            | Self::ClientReport
            | Self::CheckIn
            | Self::Profile
            | Self::ProfileChunk
            | Self::ReplayEvent
            | Self::ReplayRecording
            | Self::ReplayVideo
            | Self::UserReport
            | Self::Unknown => StorageBucket::Events,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Transaction => "transaction",
            Self::Session => "session",
            Self::Sessions => "sessions",
            Self::Attachment => "attachment",
            Self::ClientReport => "client_report",
            Self::CheckIn => "check_in",
            Self::Profile => "profile",
            Self::ProfileChunk => "profile_chunk",
            Self::ReplayEvent => "replay_event",
            Self::ReplayRecording => "replay_recording",
            Self::ReplayVideo => "replay_video",
            Self::UserReport => "user_report",
            Self::Log => "log",
            Self::Span => "span",
            Self::Metric => "metric",
            Self::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for ItemType {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "event" => Self::Event,
            "transaction" => Self::Transaction,
            "session" => Self::Session,
            "sessions" => Self::Sessions,
            "attachment" => Self::Attachment,
            "client_report" => Self::ClientReport,
            "check_in" => Self::CheckIn,
            "profile" => Self::Profile,
            "profile_chunk" => Self::ProfileChunk,
            "replay_event" => Self::ReplayEvent,
            "replay_recording" => Self::ReplayRecording,
            "replay_video" => Self::ReplayVideo,
            "user_report" | "user_feedback" => Self::UserReport,
            "log" | "otel_log" => Self::Log,
            "span" | "otel_span" => Self::Span,
            "metric" | "statsd" | "metric_buckets" => Self::Metric,
            _ => Self::Unknown,
        })
    }
}

impl std::fmt::Display for ItemType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Queue weight of one metric row, which only exists at flush.
const METRIC_ROW_BYTES: usize = 256;

fn text_len<const N: usize>(fields: [&Option<String>; N]) -> usize {
    fields.into_iter().flatten().map(String::len).sum()
}

fn span_text_len(f: &SpanFields) -> usize {
    text_len([
        &f.span_id,
        &f.trace_id,
        &f.parent_span_id,
        &f.op,
        &f.description,
        &f.status,
    ])
}

impl StorableEvent {
    /// New event with the required fields; everything optional defaults to None.
    pub fn new(
        event_id: String,
        item_type: ItemType,
        payload: Vec<u8>,
        project_id: u64,
        public_key: String,
    ) -> Self {
        Self {
            event_id,
            item_type,
            payload,
            compressed: false,
            project_id,
            public_key,
            timestamp: chrono::Utc::now().timestamp(),
            level: None,
            platform: None,
            release: None,
            environment: None,
            server_name: None,
            from_localhost: false,
            transaction_name: None,
            title: None,
            title_checked: false,
            sdk_name: None,
            sdk_version: None,
            fingerprint: None,
            monitor_slug: None,
            session_status: None,
            parent_event_id: None,
            user_identifier: None,
            tags: Vec::new(),
            session_buckets: Vec::new(),
            trace_id: None,
            duration_ms: None,
            trace_op: None,
            trace_status: None,
            span_id: None,
            parent_span_id: None,
            start_ms: None,
            embedded_spans: None,
            span_fields: None,
            log_entries: None,
        }
    }

    /// Byte weight against the queued-memory budget: the payload, any
    /// pre-extracted derived data carried alongside it, and the rows the flush
    /// builds from it.
    pub fn queued_bytes(&self) -> usize {
        let logs: usize = self
            .log_entries
            .iter()
            .flatten()
            .map(|e| {
                let f = &e.fields;
                size_of::<ParsedLogEntry>()
                    + e.payload.len()
                    + text_len([&f.level, &f.body, &f.trace_id, &f.span_id, &f.attributes])
            })
            .sum();

        // The flush copies these into every embedded span's row.
        let copied_per_span =
            self.public_key.len() + text_len([&self.release, &self.environment, &self.trace_id]);
        let embedded: usize = self
            .embedded_spans
            .iter()
            .flatten()
            .map(|s| size_of::<EmbeddedSpan>() + span_text_len(&s.fields) + copied_per_span)
            .sum();
        let span = self
            .span_fields
            .as_ref()
            .map_or(0, |f| size_of::<SpanFields>() + span_text_len(f));

        let sessions: usize = self
            .session_buckets
            .iter()
            .map(|b| {
                size_of::<SessionBucket>()
                    + b.release.len()
                    + b.environment.len()
                    + text_len([&b.did])
            })
            .sum();

        let tags: usize = self
            .tags
            .iter()
            .map(|(k, v)| size_of::<(String, String)>() + k.len() + v.len())
            .sum();

        let metrics = if self.item_type == ItemType::Metric {
            // Every row needs its own statsd line or JSON object.
            let rows = 1 + memchr::memchr2_iter(b'\n', b'{', &self.payload).count();
            METRIC_ROW_BYTES * rows.min(MAX_METRIC_ENTRIES)
        } else {
            0
        };

        self.payload.len()
            + logs
            + embedded
            + span
            + sessions
            + tags
            + text_len([&self.user_identifier])
            + metrics
    }

    /// Tags counted into `issue_tag_values`: `environment` and `release` from
    /// the event columns ahead of the SDK tags (which lose those two keys),
    /// capped at [`MAX_TAGS_PER_EVENT`].
    pub fn issue_tags(&self) -> impl Iterator<Item = (&str, &str)> {
        let synthetic = [
            ("environment", self.environment.as_deref()),
            ("release", self.release.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.filter(|v| !v.is_empty()).map(|v| (key, v)));
        let sdk = self
            .tags
            .iter()
            .filter(|(key, _)| key != "environment" && key != "release")
            .map(|(key, value)| (key.as_str(), value.as_str()));
        synthetic.chain(sdk).take(MAX_TAGS_PER_EVENT)
    }

    /// Whether the stored payload is worth compressing. Metrics re-derive their
    /// rows from the raw payload at flush, and logs and spans with fields
    /// pre-extracted at parse time don't read it at all, so compressing either
    /// is wasted work.
    pub fn should_compress_payload(&self) -> bool {
        match self.item_type.storage_bucket() {
            StorageBucket::Metrics => false,
            StorageBucket::Logs => self.log_entries.is_none(),
            StorageBucket::Spans => self.span_fields.is_none(),
            StorageBucket::Events => true,
        }
    }

    /// Compress the payload in place with zstd (idempotent via the `compressed`
    /// flag). On failure the raw payload is kept; the read path handles both.
    pub fn compress_payload(&mut self) {
        if self.compressed {
            return;
        }
        match zstd::encode_all(self.payload.as_slice(), 3) {
            Ok(compressed) => {
                self.payload = compressed;
                self.compressed = true;
            }
            Err(e) => {
                tracing::warn!(
                    event_id = %self.event_id,
                    item_type = %self.item_type,
                    payload_len = self.payload.len(),
                    "zstd compression failed, storing uncompressed: {e}"
                );
            }
        }
    }
}

#[cfg(test)]
impl StorableEvent {
    pub fn test_default(event_id: &str) -> Self {
        Self {
            event_id: event_id.to_string(),
            item_type: ItemType::Event,
            payload: vec![0],
            compressed: false,
            project_id: 1,
            public_key: "test-key".to_string(),
            timestamp: 1000,
            level: Some(Level::Error),
            platform: None,
            release: None,
            environment: None,
            server_name: None,
            from_localhost: false,
            transaction_name: None,
            title: Some("test".to_string()),
            title_checked: false,
            sdk_name: None,
            sdk_version: None,
            fingerprint: None,
            monitor_slug: None,
            session_status: None,
            parent_event_id: None,
            user_identifier: None,
            tags: Vec::new(),
            session_buckets: Vec::new(),
            trace_id: None,
            duration_ms: None,
            trace_op: None,
            trace_status: None,
            span_id: None,
            parent_span_id: None,
            start_ms: None,
            embedded_spans: None,
            span_fields: None,
            log_entries: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_VARIANTS: &[(&str, ItemType)] = &[
        ("event", ItemType::Event),
        ("transaction", ItemType::Transaction),
        ("session", ItemType::Session),
        ("sessions", ItemType::Sessions),
        ("attachment", ItemType::Attachment),
        ("client_report", ItemType::ClientReport),
        ("check_in", ItemType::CheckIn),
        ("profile", ItemType::Profile),
        ("profile_chunk", ItemType::ProfileChunk),
        ("replay_event", ItemType::ReplayEvent),
        ("replay_recording", ItemType::ReplayRecording),
        ("replay_video", ItemType::ReplayVideo),
        ("user_report", ItemType::UserReport),
        ("log", ItemType::Log),
        ("span", ItemType::Span),
        ("metric", ItemType::Metric),
    ];

    fn extracted(item_type: ItemType, payload: &[u8]) -> StorableEvent {
        let mut event =
            StorableEvent::new(String::new(), item_type, payload.to_vec(), 1, "k".into());
        crate::ingest::envelope::extract_fields_for_test(payload, &item_type, &mut event);
        event
    }

    #[test]
    fn span_with_fields_is_not_compressed() {
        let payload = br#"{"span_id":"a1b2c3d4e5f60718","op":"db"}"#;
        let raw = StorableEvent::new(
            String::new(),
            ItemType::Span,
            payload.to_vec(),
            1,
            "k".into(),
        );
        assert!(raw.should_compress_payload());

        let event = extracted(ItemType::Span, payload);
        assert!(event.span_fields.is_some());
        assert!(!event.should_compress_payload());
    }

    #[test]
    fn queued_bytes_counts_log_entries_once() {
        for (payload, text) in [
            (
                br#"{"items":[{"body":"first"},{"body":"second"}]}"#.as_slice(),
                "firstsecond",
            ),
            (br#"{"body":"only","level":"info"}"#.as_slice(), "onlyinfo"),
        ] {
            let event = extracted(ItemType::Log, payload);
            let entries = event.log_entries.as_ref().expect("entries extracted");
            let payloads: usize = entries.iter().map(|e| e.payload.len()).sum();
            assert!(payloads > 0);
            assert_eq!(
                event.queued_bytes(),
                payloads + entries.len() * size_of::<ParsedLogEntry>() + text.len()
            );
        }
    }

    #[test]
    fn queued_bytes_weighs_logs_spans_buckets_and_metrics() {
        let base = || {
            let mut e = StorableEvent::test_default("e1");
            e.payload = vec![0; 10];
            e.public_key = "key".into();
            e
        };
        assert_eq!(base().queued_bytes(), 10);

        let fields = SpanFields {
            span_id: Some("1".repeat(16)),
            trace_id: Some("2".repeat(32)),
            parent_span_id: Some("3".repeat(16)),
            op: Some("4".repeat(5)),
            description: Some("5".repeat(100)),
            status: Some("6".repeat(2)),
            duration_ms: Some(1),
            start_ms: Some(1),
        };
        let fields_text = 16 + 32 + 16 + 5 + 100 + 2;

        let mut e = base();
        e.span_fields = Some(fields.clone());
        assert_eq!(
            e.queued_bytes(),
            10 + size_of::<SpanFields>() + fields_text,
            "standalone span"
        );

        let mut e = base();
        e.release = Some("r".repeat(20));
        e.environment = Some("e".repeat(4));
        e.trace_id = Some("t".repeat(32));
        let embedded = EmbeddedSpan {
            fields,
            timestamp: None,
        };
        e.embedded_spans = Some(vec![embedded; 3]);
        assert_eq!(
            e.queued_bytes(),
            10 + 3 * (size_of::<EmbeddedSpan>() + fields_text + 20 + 4 + 32 + "key".len()),
            "embedded spans"
        );

        let mut e = base();
        e.log_entries = Some(vec![
            ParsedLogEntry {
                payload: vec![0; 50],
                compressed: false,
                timestamp: None,
                fields: crate::ingest::parse_log::LogFields {
                    level: Some("info".into()),
                    body: Some("b".repeat(30)),
                    trace_id: Some("t".repeat(32)),
                    span_id: Some("s".repeat(16)),
                    attributes: Some("a".repeat(40)),
                },
            };
            2
        ]);
        assert_eq!(
            e.queued_bytes(),
            10 + 2 * (size_of::<ParsedLogEntry>() + 50 + 4 + 30 + 32 + 16 + 40),
            "logs"
        );

        let mut e = base();
        e.session_buckets = vec![
            SessionBucket {
                release: "r".repeat(20),
                environment: "e".repeat(4),
                started_ts: 0,
                total: 1,
                crashed: 0,
                errored: 0,
                errored_sid: None,
                abnormal: 0,
                did: Some("d".repeat(9)),
                is_aggregate: false,
            };
            2
        ];
        assert_eq!(
            e.queued_bytes(),
            10 + 2 * (size_of::<SessionBucket>() + 20 + 4 + 9),
            "session buckets"
        );

        let mut e = base();
        e.tags = vec![("k".repeat(3), "v".repeat(7)), ("k".into(), "v".into())];
        e.user_identifier = Some("u".repeat(8));
        assert_eq!(
            e.queued_bytes(),
            10 + 2 * size_of::<(String, String)>() + 10 + 2 + 8,
            "tags and user"
        );

        let metric = |payload: &str| {
            let mut e = base();
            e.item_type = ItemType::Metric;
            e.payload = payload.as_bytes().to_vec();
            e.queued_bytes() - payload.len()
        };
        assert_eq!(metric("a:1|c"), 256);
        assert_eq!(metric("a:1|c\nb:1|c"), 2 * 256);
        assert_eq!(metric(r#"[{"name":"a"},{"name":"b"}]"#), 3 * 256);
        assert_eq!(metric(&"\n".repeat(20_000)), 10_000 * 256);
    }

    #[test]
    fn issue_tags_put_columns_first_and_drop_sdk_duplicates() {
        let mut event = StorableEvent::test_default("e1");
        event.environment = Some("prod".into());
        event.release = Some(String::new());
        event.tags = vec![
            ("environment".into(), "sdk-env".into()),
            ("release".into(), "sdk-rel".into()),
            ("browser".into(), "chrome".into()),
        ];
        let tags: Vec<_> = event.issue_tags().collect();
        assert_eq!(tags, vec![("environment", "prod"), ("browser", "chrome")]);

        event.tags = (0..MAX_TAGS_PER_EVENT)
            .map(|i| (format!("k{i}"), "v".into()))
            .collect();
        event.release = Some("1.0".into());
        let tags: Vec<_> = event.issue_tags().collect();
        assert_eq!(tags.len(), MAX_TAGS_PER_EVENT);
        assert_eq!(tags[..2], [("environment", "prod"), ("release", "1.0")]);
    }

    #[test]
    fn from_str_as_str_round_trip() {
        for (s, variant) in ALL_VARIANTS {
            assert_eq!(s.parse::<ItemType>().unwrap(), *variant);
            assert_eq!(variant.as_str(), *s);
        }
    }

    #[test]
    fn from_str_unknown_input() {
        assert_eq!("garbage".parse::<ItemType>().unwrap(), ItemType::Unknown);
        assert_eq!("".parse::<ItemType>().unwrap(), ItemType::Unknown);
    }

    #[test]
    fn unknown_as_str() {
        assert_eq!(ItemType::Unknown.as_str(), "unknown");
    }

    #[test]
    fn from_str_aliases() {
        assert_eq!("otel_log".parse::<ItemType>().unwrap(), ItemType::Log);
        assert_eq!("otel_span".parse::<ItemType>().unwrap(), ItemType::Span);
        assert_eq!("statsd".parse::<ItemType>().unwrap(), ItemType::Metric);
        assert_eq!(
            "metric_buckets".parse::<ItemType>().unwrap(),
            ItemType::Metric
        );
        assert_eq!(
            "profile_chunk".parse::<ItemType>().unwrap(),
            ItemType::ProfileChunk
        );
        assert_eq!(
            "replay_video".parse::<ItemType>().unwrap(),
            ItemType::ReplayVideo
        );
    }
    #[test]
    fn display_matches_as_str() {
        for (_, variant) in ALL_VARIANTS {
            assert_eq!(format!("{variant}"), variant.as_str());
        }
        assert_eq!(format!("{}", ItemType::Unknown), "unknown");
    }

    // --- Level ---

    #[test]
    fn level_from_str_round_trip() {
        let cases = &[
            ("debug", Level::Debug),
            ("info", Level::Info),
            ("warning", Level::Warning),
            ("error", Level::Error),
            ("fatal", Level::Fatal),
        ];
        for (s, variant) in cases {
            assert_eq!(s.parse::<Level>().unwrap(), *variant);
            assert_eq!(variant.as_str(), *s);
            assert_eq!(format!("{variant}"), *s);
        }
    }

    #[test]
    fn level_from_str_case_insensitive() {
        assert_eq!("ERROR".parse::<Level>().unwrap(), Level::Error);
        assert_eq!("Warning".parse::<Level>().unwrap(), Level::Warning);
        assert_eq!("DEBUG".parse::<Level>().unwrap(), Level::Debug);
    }

    #[test]
    fn level_from_str_aliases() {
        assert_eq!("warn".parse::<Level>().unwrap(), Level::Warning);
        assert_eq!("log".parse::<Level>().unwrap(), Level::Info);
        assert_eq!("critical".parse::<Level>().unwrap(), Level::Fatal);
        assert_eq!("CRITICAL".parse::<Level>().unwrap(), Level::Fatal);
    }

    #[test]
    fn level_from_str_unknown_input() {
        assert_eq!("garbage".parse::<Level>().unwrap(), Level::Unknown);
        assert_eq!("".parse::<Level>().unwrap(), Level::Unknown);
    }

    #[test]
    fn level_rank_ordering() {
        assert!(Level::Debug.rank() < Level::Info.rank());
        assert!(Level::Info.rank() < Level::Warning.rank());
        assert!(Level::Warning.rank() < Level::Error.rank());
        assert!(Level::Error.rank() < Level::Fatal.rank());
    }
}
