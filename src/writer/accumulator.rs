use crate::ingest::models::{ItemType, Level, StorableEvent};
use crate::queries::client_reports::{for_each_outcome, OutcomeKey};
use simple_hll::HyperLogLog;
use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

/// Test default; production batch size comes from `storage.ingest_batch_size`.
#[cfg(test)]
pub(super) const BATCH_SIZE: usize = 2000;
pub(super) const AGGREGATION_FLUSH_INTERVAL_MS: u128 = 1000;
/// How long aggregation flushes may fail before the delta is dropped; the batch retry ladder's total.
pub(super) const AGG_FLUSH_GIVE_UP: Duration = Duration::from_secs(12);
pub(super) const AGGREGATION_FLUSH_FINGERPRINT_THRESHOLD: usize = 1000;
pub(super) const AGGREGATION_FLUSH_TAG_THRESHOLD: usize = 10_000;

/// Number of log2 duration histogram buckets per transaction rollup row.
pub(super) const TXN_DURATION_BUCKETS: usize = 24;

/// Cap on distinct environments tracked per fingerprint delta; guards against a
/// flood of unique env strings bloating memory. Once full, new envs are ignored.
const MAX_DELTA_ENVIRONMENTS: usize = 16;

/// Cap on distinct releases tracked per flush. A project runs a handful of live
/// versions; the cap only bites when a client floods unique release strings. A
/// version dropped here is picked up from the next event that carries it, but a
/// one-shot version arriving in a saturated batch is lost.
const MAX_DELTA_RELEASES: usize = 1000;

/// Version strings are client-supplied and every distinct one now becomes a
/// permanent row, so cap the length. Matches Sentry's `MAX_VERSION_LENGTH`.
const MAX_RELEASE_VERSION_LEN: usize = 200;

/// The first platform a project sends sticks, so skip values no SDK sends.
/// Matches the `max_length` of Sentry's `Project.platform`.
const MAX_PLATFORM_LEN: usize = 64;

/// Map a duration in milliseconds to its log2 histogram bucket, clamped to
/// `0..=23`. Bucket b covers `[2^b, 2^(b+1))` ms.
pub(super) fn duration_bucket(ms: i64) -> usize {
    let ms = ms.max(1) as u64;
    ((63 - ms.leading_zeros()) as usize).min(TXN_DURATION_BUCKETS - 1)
}

/// Floor a unix-seconds timestamp to UTC midnight.
pub(super) fn day_bucket(ts: i64) -> i64 {
    (ts / 86400) * 86400
}

/// A transaction is "failed" when its trace status is set and not one of the
/// healthy terminal states. A missing status is treated as success.
pub(super) fn is_failed(status: Option<&str>) -> bool {
    match status {
        Some(s) => !matches!(s, "ok" | "cancelled" | "unknown"),
        None => false,
    }
}

/// Tracks accumulated changes for a single fingerprint between flushes.
#[derive(Clone)]
pub(super) struct IssueDelta {
    pub project_id: u64,
    pub event_count: u64,
    pub first_seen: i64,
    pub last_seen: i64,
    pub title: Option<String>,
    pub level: Option<Level>,
    pub item_type: String,
    pub hll: HyperLogLog<12>,
    pub has_hll_data: bool,
    /// Distinct environments this fingerprint occurred in this flush; matched
    /// against integration `environment_filter` (capped at `MAX_DELTA_ENVIRONMENTS`).
    pub environments: BTreeSet<String>,
}

/// Tracks accumulated session rollup for a (project, release, environment).
#[derive(Clone)]
pub(super) struct SessionDelta {
    pub total: u64,
    pub crashed: u64,
    pub errored: u64,
    pub abnormal: u64,
    pub first_seen: i64,
    pub last_seen: i64,
    pub users_hll: HyperLogLog<12>,
    pub users_crashed_hll: HyperLogLog<12>,
    pub has_user_data: bool,
    pub has_aggregate: bool,
}

impl SessionDelta {
    fn new() -> Self {
        Self {
            total: 0,
            crashed: 0,
            errored: 0,
            abnormal: 0,
            first_seen: i64::MAX,
            last_seen: i64::MIN,
            users_hll: HyperLogLog::new(),
            users_crashed_hll: HyperLogLog::new(),
            has_user_data: false,
            has_aggregate: false,
        }
    }
}

/// Tracks the event-timestamp span a release was seen over between flushes.
#[derive(Clone)]
pub(super) struct ReleaseDelta {
    pub first_seen: i64,
    pub last_seen: i64,
}

/// Tracks accumulated transaction performance rollup for a
/// (project, transaction_name, hour_bucket).
#[derive(Clone)]
pub(super) struct TxnDelta {
    pub count: u64,
    pub sum_duration_ms: u64,
    pub failed_count: u64,
    pub buckets: [u64; TXN_DURATION_BUCKETS],
    pub users_hll: HyperLogLog<12>,
    pub has_user_data: bool,
    pub first_seen: i64,
    pub last_seen: i64,
}

impl TxnDelta {
    fn new() -> Self {
        Self {
            count: 0,
            sum_duration_ms: 0,
            failed_count: 0,
            buckets: [0; TXN_DURATION_BUCKETS],
            users_hll: HyperLogLog::new(),
            has_user_data: false,
            first_seen: i64::MAX,
            last_seen: i64::MIN,
        }
    }
}

/// Holds in-memory issue and tag deltas until we're ready to flush them to SQLite.
#[derive(Clone)]
pub(super) struct Accumulators {
    /// Issue deltas -- keyed by (project_id, fingerprint), so two projects
    /// sharing a fingerprint never merge before the upsert.
    pub issues: HashMap<(u64, String), IssueDelta>,
    /// Tag counts -- keyed by (project_id, fingerprint, tag_key, tag_value)
    pub tags: HashMap<(u64, String, String, String), u64>,
    /// Session rollups -- keyed by (project_id, release, environment, day_bucket)
    pub session_aggregates: HashMap<(u64, String, String, i64), SessionDelta>,
    /// Transaction perf rollups -- keyed by (project_id, transaction_name, hour_bucket)
    pub transaction_metrics: HashMap<(u64, String, i64), TxnDelta>,
    /// Client-report dropped-event quantities -- keyed by (project_id, hour_bucket, category, reason)
    pub client_report_outcomes: HashMap<OutcomeKey, u64>,
    /// Releases observed on events -- keyed by (project_id, version)
    pub releases: HashMap<(u64, String), ReleaseDelta>,
    /// First platform seen per project, written only where `projects.platform` is NULL.
    pub platforms: HashMap<u64, String>,
    pub last_flush: Instant,
    /// Start of the current run of failed aggregation flushes; never merged from a scratch.
    pub failing_since: Option<Instant>,
}

impl Accumulators {
    pub fn new() -> Self {
        Self {
            issues: HashMap::new(),
            tags: HashMap::new(),
            session_aggregates: HashMap::new(),
            transaction_metrics: HashMap::new(),
            client_report_outcomes: HashMap::new(),
            releases: HashMap::new(),
            platforms: HashMap::new(),
            last_flush: Instant::now(),
            failing_since: None,
        }
    }

    /// Drop every delta and restart the flush timer and failure window.
    pub fn reset_deltas(&mut self) {
        self.issues.clear();
        self.tags.clear();
        self.session_aggregates.clear();
        self.transaction_metrics.clear();
        self.client_report_outcomes.clear();
        self.releases.clear();
        self.platforms.clear();
        self.failing_since = None;
        self.last_flush = Instant::now();
    }

    /// Record a failed flush; returns true if the delta was dropped after `AGG_FLUSH_GIVE_UP`.
    pub fn note_flush_failure(&mut self) -> bool {
        // Nothing held means nothing to give up on (a failed batch on an empty delta).
        if self.is_empty() {
            self.failing_since = None;
            return false;
        }
        let since = *self.failing_since.get_or_insert_with(Instant::now);
        if since.elapsed() < AGG_FLUSH_GIVE_UP {
            return false;
        }
        tracing::error!(
            issues = self.issues.len(),
            tags = self.tags.len(),
            sessions = self.session_aggregates.len(),
            transactions = self.transaction_metrics.len(),
            client_reports = self.client_report_outcomes.len(),
            releases = self.releases.len(),
            platforms = self.platforms.len(),
            "dropping aggregation delta after repeated flush failures"
        );
        self.reset_deltas();
        true
    }

    pub fn accumulate(&mut self, event: &StorableEvent) {
        // Sessions carry no fingerprint, so roll them up before the early-return.
        self.accumulate_sessions(event);
        // Transactions carry no fingerprint either -- roll up before returning.
        self.accumulate_transactions(event);
        self.accumulate_client_report(event);
        // Every item type can carry a release, fingerprint or not.
        self.accumulate_releases(event);
        self.accumulate_platform(event);

        let fp = match event.fingerprint.as_ref() {
            Some(fp) => fp,
            None => return,
        };

        let delta = self
            .issues
            .entry((event.project_id, fp.clone()))
            .or_insert_with(|| IssueDelta {
                project_id: event.project_id,
                event_count: 0,
                first_seen: i64::MAX,
                last_seen: i64::MIN,
                title: None,
                level: None,
                item_type: event.item_type.as_str().to_string(),
                hll: HyperLogLog::new(),
                has_hll_data: false,
                environments: BTreeSet::new(),
            });

        if let Some(env) = event.environment.as_deref() {
            if !env.is_empty() && delta.environments.len() < MAX_DELTA_ENVIRONMENTS {
                delta.environments.insert(env.to_string());
            }
        }

        delta.event_count += 1;
        // Skip bogus timestamps -- negative or more than a year in the future
        let ts = event.timestamp;
        if ts > 0 && ts < chrono::Utc::now().timestamp() + 86400 * 365 {
            delta.first_seen = delta.first_seen.min(ts);
            delta.last_seen = delta.last_seen.max(ts);
        }
        if event.title.is_some() {
            delta.title.clone_from(&event.title);
        }
        if event.level.is_some() {
            delta.level.clone_from(&event.level);
        }

        if let Some(ref user_id) = event.user_identifier {
            delta.hll.add_object(user_id);
            delta.has_hll_data = true;
        }

        for (key, value) in event.issue_tags() {
            *self
                .tags
                .entry((
                    event.project_id,
                    fp.clone(),
                    key.to_string(),
                    value.to_string(),
                ))
                .or_insert(0) += 1;
        }
    }

    /// Materialize the releases an event mentions, so a version that only ever
    /// arrives on ingest still becomes a row in `releases` (Sentry does the same
    /// on first sight of a version).
    fn accumulate_releases(&mut self, event: &StorableEvent) {
        let ts = event.timestamp;
        // One clock read per event, so every bucket is judged against the same bound.
        let max_ts = chrono::Utc::now().timestamp() + 86400 * 365;
        if let Some(release) = event.release.as_deref() {
            self.touch_release(event.project_id, release, ts, max_ts);
        }
        for bucket in &event.session_buckets {
            let seen = if bucket.started_ts > 0 {
                bucket.started_ts
            } else {
                ts
            };
            self.touch_release(event.project_id, &bucket.release, seen, max_ts);
        }
    }

    fn accumulate_platform(&mut self, event: &StorableEvent) {
        let Some(platform) = event.platform.as_deref().map(str::trim) else {
            return;
        };
        if !platform.is_empty() && platform.len() <= MAX_PLATFORM_LEN {
            self.platforms
                .entry(event.project_id)
                .or_insert_with(|| platform.to_string());
        }
    }

    fn touch_release(&mut self, project_id: u64, version: &str, ts: i64, max_ts: i64) {
        // Same bogus-timestamp guard as issues: negative or over a year out.
        if version.is_empty() || version.len() > MAX_RELEASE_VERSION_LEN || ts <= 0 || ts >= max_ts
        {
            return;
        }
        match self.releases.get_mut(&(project_id, version.to_string())) {
            Some(delta) => {
                delta.first_seen = delta.first_seen.min(ts);
                delta.last_seen = delta.last_seen.max(ts);
            }
            None => {
                if self.releases.len() >= MAX_DELTA_RELEASES {
                    return;
                }
                self.releases.insert(
                    (project_id, version.to_string()),
                    ReleaseDelta {
                        first_seen: ts,
                        last_seen: ts,
                    },
                );
            }
        }
    }

    fn accumulate_sessions(&mut self, event: &StorableEvent) {
        if event.session_buckets.is_empty() {
            return;
        }
        for bucket in &event.session_buckets {
            // `started_ts` carries the session's own start (parsed from rfc3339
            // in the envelope; the aggregate's bucket start otherwise), falling
            // back to the event timestamp. Bucketing by it keeps the daily trend
            // honest instead of collapsing every session onto the ingest day.
            let seen = bucket.started_ts;
            let key = (
                event.project_id,
                bucket.release.clone(),
                bucket.environment.clone(),
                day_bucket(seen),
            );
            let delta = self
                .session_aggregates
                .entry(key)
                .or_insert_with(SessionDelta::new);

            // An individual session counts toward the total on its init update
            // only; its terminal update adds to the failure counters alone.
            delta.total = delta.total.saturating_add(bucket.total);
            delta.crashed = delta.crashed.saturating_add(bucket.crashed);
            delta.errored = delta.errored.saturating_add(bucket.errored);
            delta.abnormal = delta.abnormal.saturating_add(bucket.abnormal);

            if seen > 0 {
                delta.first_seen = delta.first_seen.min(seen);
                delta.last_seen = delta.last_seen.max(seen);
            }

            if let Some(ref did) = bucket.did {
                delta.users_hll.add_object(did);
                delta.has_user_data = true;
                if bucket.crashed > 0 {
                    delta.users_crashed_hll.add_object(did);
                }
            }
            if bucket.is_aggregate {
                delta.has_aggregate = true;
            }
        }
    }

    fn accumulate_transactions(&mut self, event: &StorableEvent) {
        if event.item_type != ItemType::Transaction {
            return;
        }
        let Some(duration) = event.duration_ms else {
            return;
        };
        if event.transaction_name.is_none() {
            return;
        }
        let name = event.transaction_name.clone().unwrap();

        let ts = event.timestamp;
        let hour_bucket = (ts / 3600) * 3600;
        let key = (event.project_id, name, hour_bucket);
        let delta = self
            .transaction_metrics
            .entry(key)
            .or_insert_with(TxnDelta::new);

        delta.count = delta.count.saturating_add(1);
        delta.sum_duration_ms = delta.sum_duration_ms.saturating_add(duration.max(0) as u64);
        delta.buckets[duration_bucket(duration)] += 1;
        if is_failed(event.trace_status.as_deref()) {
            delta.failed_count = delta.failed_count.saturating_add(1);
        }
        delta.first_seen = delta.first_seen.min(ts);
        delta.last_seen = delta.last_seen.max(ts);

        if let Some(ref user_id) = event.user_identifier {
            delta.users_hll.add_object(user_id);
            delta.has_user_data = true;
        }
    }

    fn accumulate_client_report(&mut self, event: &StorableEvent) {
        if event.item_type != ItemType::ClientReport {
            return;
        }
        let hour_bucket = (event.timestamp / 3600) * 3600;
        for_each_outcome(&event.payload, |category, reason, quantity| {
            let total = self
                .client_report_outcomes
                .entry((event.project_id, hour_bucket, category, reason))
                .or_insert(0);
            *total = total.saturating_add(quantity);
        });
    }

    /// Fold `other` (a batch-local scratch) into `self` with the same combination semantics as `accumulate`, iterating only `other`'s batch-bounded entries and leaving `last_flush` and `failing_since` untouched.
    pub fn merge(&mut self, other: &Accumulators) {
        for (key, src) in &other.issues {
            match self.issues.get_mut(key) {
                Some(dst) => {
                    dst.event_count += src.event_count;
                    dst.first_seen = dst.first_seen.min(src.first_seen);
                    dst.last_seen = dst.last_seen.max(src.last_seen);
                    if src.title.is_some() {
                        dst.title.clone_from(&src.title);
                    }
                    if src.level.is_some() {
                        dst.level = src.level;
                    }
                    dst.hll.merge(&src.hll);
                    dst.has_hll_data |= src.has_hll_data;
                    for env in &src.environments {
                        if dst.environments.len() >= MAX_DELTA_ENVIRONMENTS {
                            break;
                        }
                        dst.environments.insert(env.clone());
                    }
                }
                None => {
                    self.issues.insert(key.clone(), src.clone());
                }
            }
        }

        for (key, count) in &other.tags {
            *self.tags.entry(key.clone()).or_insert(0) += *count;
        }

        for (key, src) in &other.session_aggregates {
            match self.session_aggregates.get_mut(key) {
                Some(dst) => {
                    dst.total = dst.total.saturating_add(src.total);
                    dst.crashed = dst.crashed.saturating_add(src.crashed);
                    dst.errored = dst.errored.saturating_add(src.errored);
                    dst.abnormal = dst.abnormal.saturating_add(src.abnormal);
                    dst.first_seen = dst.first_seen.min(src.first_seen);
                    dst.last_seen = dst.last_seen.max(src.last_seen);
                    dst.users_hll.merge(&src.users_hll);
                    dst.users_crashed_hll.merge(&src.users_crashed_hll);
                    dst.has_user_data |= src.has_user_data;
                    dst.has_aggregate |= src.has_aggregate;
                }
                None => {
                    self.session_aggregates.insert(key.clone(), src.clone());
                }
            }
        }

        for (key, src) in &other.releases {
            match self.releases.get_mut(key) {
                Some(dst) => {
                    dst.first_seen = dst.first_seen.min(src.first_seen);
                    dst.last_seen = dst.last_seen.max(src.last_seen);
                }
                None => {
                    if self.releases.len() < MAX_DELTA_RELEASES {
                        self.releases.insert(key.clone(), src.clone());
                    }
                }
            }
        }

        for (project_id, platform) in &other.platforms {
            self.platforms
                .entry(*project_id)
                .or_insert_with(|| platform.clone());
        }

        for (key, quantity) in &other.client_report_outcomes {
            let total = self.client_report_outcomes.entry(key.clone()).or_insert(0);
            *total = total.saturating_add(*quantity);
        }

        for (key, src) in &other.transaction_metrics {
            match self.transaction_metrics.get_mut(key) {
                Some(dst) => {
                    dst.count = dst.count.saturating_add(src.count);
                    dst.sum_duration_ms = dst.sum_duration_ms.saturating_add(src.sum_duration_ms);
                    dst.failed_count = dst.failed_count.saturating_add(src.failed_count);
                    for (d, s) in dst.buckets.iter_mut().zip(src.buckets.iter()) {
                        *d = d.saturating_add(*s);
                    }
                    dst.users_hll.merge(&src.users_hll);
                    dst.has_user_data |= src.has_user_data;
                    dst.first_seen = dst.first_seen.min(src.first_seen);
                    dst.last_seen = dst.last_seen.max(src.last_seen);
                }
                None => {
                    self.transaction_metrics.insert(key.clone(), src.clone());
                }
            }
        }
    }

    pub fn should_flush(&self) -> bool {
        self.last_flush.elapsed().as_millis() >= AGGREGATION_FLUSH_INTERVAL_MS
            || self.issues.len() >= AGGREGATION_FLUSH_FINGERPRINT_THRESHOLD
            || self.tags.len() >= AGGREGATION_FLUSH_TAG_THRESHOLD
            || self.session_aggregates.len() >= AGGREGATION_FLUSH_FINGERPRINT_THRESHOLD
            || self.transaction_metrics.len() >= AGGREGATION_FLUSH_FINGERPRINT_THRESHOLD
            || self.client_report_outcomes.len() >= AGGREGATION_FLUSH_FINGERPRINT_THRESHOLD
            // At the cap new versions get dropped, so flush rather than lose them.
            || self.releases.len() >= MAX_DELTA_RELEASES
    }

    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
            && self.tags.is_empty()
            && self.session_aggregates.is_empty()
            && self.transaction_metrics.is_empty()
            && self.client_report_outcomes.is_empty()
            && self.releases.is_empty()
            && self.platforms.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_bucket_boundaries() {
        assert_eq!(duration_bucket(1), 0);
        assert_eq!(duration_bucket(2), 1);
        assert_eq!(duration_bucket(3), 1);
        assert_eq!(duration_bucket(4), 2);
        assert_eq!(duration_bucket(1024), 10);
        assert_eq!(duration_bucket(0), 0);
        assert_eq!(duration_bucket(-5), 0);
        assert_eq!(duration_bucket(i64::MAX), 23);
        assert_eq!(duration_bucket(1 << 23), 23);
        assert_eq!(duration_bucket(1 << 24), 23);
    }

    #[test]
    fn day_bucket_floors_to_utc_midnight() {
        assert_eq!(day_bucket(0), 0);
        assert_eq!(day_bucket(86399), 0);
        assert_eq!(day_bucket(86400), 86400);
        assert_eq!(day_bucket(86401), 86400);
        // 2021-01-01 12:00:00 UTC -> floor to 2021-01-01 00:00:00 UTC
        assert_eq!(day_bucket(1_609_502_400), 1_609_459_200);
    }

    fn client_report_event(
        event_id: &str,
        project_id: u64,
        ts: i64,
        body: &serde_json::Value,
    ) -> StorableEvent {
        let mut e = StorableEvent::new(
            event_id.to_string(),
            ItemType::ClientReport,
            serde_json::to_vec(body).unwrap(),
            project_id,
            "k".to_string(),
        );
        e.timestamp = ts;
        e
    }

    #[test]
    fn client_reports_roll_up_per_project_hour_category_reason() {
        let hour = 1_700_002_800;
        let body = serde_json::json!({
            "discarded_events": [{"category": "error", "reason": "sample_rate", "quantity": 4}],
            "rate_limited_events": [
                {"category": "error", "reason": "sample_rate", "quantity": 1},
                {"category": "transaction", "quantity": 2}
            ]
        });
        let mut acc = Accumulators::new();
        acc.accumulate(&client_report_event("a", 1, hour + 10, &body));
        let mut compressed = client_report_event("b", 1, hour + 3599, &body);
        compressed.compress_payload();
        assert!(compressed.compressed);
        acc.accumulate(&compressed);
        acc.accumulate(&client_report_event("c", 1, hour + 3600, &body));
        acc.accumulate(&client_report_event("d", 2, hour, &body));
        // Not a client report: same shape, never rolled up.
        let mut other = client_report_event("e", 1, hour, &body);
        other.item_type = ItemType::Event;
        acc.accumulate(&other);

        let key = |p: u64, h: i64, c: &str, r: &str| (p, h, c.to_string(), r.to_string());
        let mut scratch = Accumulators::new();
        scratch.accumulate(&client_report_event("f", 1, hour, &body));
        acc.merge(&scratch);

        let expected: HashMap<OutcomeKey, u64> = [
            (key(1, hour, "error", "sample_rate"), 15),
            (key(1, hour, "transaction", "unknown"), 6),
            (key(1, hour + 3600, "error", "sample_rate"), 5),
            (key(1, hour + 3600, "transaction", "unknown"), 2),
            (key(2, hour, "error", "sample_rate"), 5),
            (key(2, hour, "transaction", "unknown"), 2),
        ]
        .into_iter()
        .collect();
        assert_eq!(acc.client_report_outcomes, expected);
        assert!(!acc.is_empty());
    }

    #[test]
    fn client_report_accumulation_caps_entries() {
        let entries = |reason: &str| {
            (0..100)
                .map(|i| serde_json::json!({"category": "error", "reason": format!("{reason}{i}"), "quantity": 1}))
                .collect::<Vec<_>>()
        };
        let body = serde_json::json!({
            "discarded_events": entries("d"),
            "rate_limited_events": entries("r"),
        });
        let mut acc = Accumulators::new();
        acc.accumulate(&client_report_event("cap", 1, 0, &body));
        assert_eq!(acc.client_report_outcomes.len(), 128);
        let key = |r: &str| (1, 0, "error".to_string(), r.to_string());
        assert!(acc.client_report_outcomes.contains_key(&key("d63")));
        assert!(!acc.client_report_outcomes.contains_key(&key("d64")));
        assert!(acc.client_report_outcomes.contains_key(&key("r63")));
        assert!(!acc.client_report_outcomes.contains_key(&key("r64")));
    }

    use crate::ingest::models::SessionBucket;

    fn session_event(event_id: &str, ts: i64, bucket: SessionBucket) -> StorableEvent {
        let mut e = StorableEvent::new(
            event_id.to_string(),
            ItemType::Session,
            vec![0],
            1,
            "k".to_string(),
        );
        e.timestamp = ts;
        e.release = Some(bucket.release.clone());
        e.session_buckets = vec![bucket];
        e
    }

    fn sess_bucket(ts: i64, total: u64, crashed: u64) -> SessionBucket {
        SessionBucket {
            release: "app@1.0".to_string(),
            environment: "prod".to_string(),
            started_ts: ts,
            total,
            crashed,
            errored: 0,
            errored_sid: None,
            abnormal: 0,
            did: None,
            is_aggregate: false,
        }
    }

    #[test]
    fn sessions_on_two_days_produce_two_keys() {
        let mut acc = Accumulators::new();
        let day1 = 1_609_459_200; // 2021-01-01 00:00:00 UTC
        let day2 = day1 + 86400; // 2021-01-02

        acc.accumulate(&session_event(
            "d1",
            day1 + 100,
            sess_bucket(day1 + 100, 5, 1),
        ));
        acc.accumulate(&session_event(
            "d1b",
            day1 + 200,
            sess_bucket(day1 + 200, 3, 0),
        ));
        acc.accumulate(&session_event(
            "d2",
            day2 + 100,
            sess_bucket(day2 + 100, 7, 2),
        ));

        assert_eq!(acc.session_aggregates.len(), 2);
        let k1 = (1u64, "app@1.0".to_string(), "prod".to_string(), day1);
        let k2 = (1u64, "app@1.0".to_string(), "prod".to_string(), day2);
        assert_eq!(acc.session_aggregates[&k1].total, 8);
        assert_eq!(acc.session_aggregates[&k1].crashed, 1);
        assert_eq!(acc.session_aggregates[&k2].total, 7);
        assert_eq!(acc.session_aggregates[&k2].crashed, 2);
    }

    #[test]
    fn non_init_terminal_update_adds_nothing_to_total() {
        let mut acc = Accumulators::new();
        let ts = 1_609_459_200; // 2021-01-01 00:00:00 UTC
        acc.accumulate(&session_event("s", ts, sess_bucket(ts, 0, 1)));

        let key = (1u64, "app@1.0".to_string(), "prod".to_string(), ts);
        let d = &acc.session_aggregates[&key];
        assert_eq!(d.total, 0);
        assert_eq!(d.crashed, 1);
    }

    /// Runs session payloads through the envelope parser and the errored-session set into one accumulator.
    fn accumulate_session_payloads(payloads: &[&str]) -> Accumulators {
        let seen = crate::ingest::models::new_errored_sessions();
        let mut acc = Accumulators::new();
        for (i, payload) in payloads.iter().enumerate() {
            let mut e = StorableEvent::new(
                format!("s{i}"),
                ItemType::Session,
                payload.as_bytes().to_vec(),
                1,
                "k".to_string(),
            );
            crate::ingest::envelope::extract_fields_for_test(
                payload.as_bytes(),
                &ItemType::Session,
                &mut e,
            );
            crate::ingest::models::count_errored_once(&seen, &mut e.session_buckets);
            acc.accumulate(&e);
        }
        acc
    }

    fn single_session_delta(acc: &Accumulators) -> (u64, u64, u64, u64) {
        assert_eq!(acc.session_aggregates.len(), 1);
        let d = acc.session_aggregates.values().next().unwrap();
        (d.total, d.errored, d.crashed, d.abnormal)
    }

    #[test]
    fn init_errored_exited_sequence_counts_one_session_one_errored() {
        let acc = accumulate_session_payloads(&[
            r#"{"sid":"s1","init":true,"status":"ok","errors":0,"attrs":{}}"#,
            r#"{"sid":"s1","status":"ok","errors":1,"attrs":{}}"#,
            r#"{"sid":"s1","status":"exited","errors":1,"attrs":{}}"#,
        ]);
        assert_eq!(single_session_delta(&acc), (1, 1, 0, 0));
    }

    #[test]
    fn session_sequences_count_errored_once() {
        type Counts = (u64, u64, u64, u64);
        // The first update of each sequence is the init; counts are (total, errored, crashed, abnormal).
        let table: [(&[(&str, u64)], Counts); 13] = [
            (&[("ok", 0)], (1, 0, 0, 0)),
            (&[("ok", 0), ("ok", 1)], (1, 1, 0, 0)),
            (
                &[("ok", 0), ("ok", 1), ("ok", 2), ("exited", 2)],
                (1, 1, 0, 0),
            ),
            (&[("ok", 1), ("exited", 1)], (1, 1, 0, 0)),
            (&[("exited", 2)], (1, 1, 0, 0)),
            (&[("ok", 0), ("unhandled", 1)], (1, 1, 0, 0)),
            (&[("ok", 0), ("crashed", 1)], (1, 0, 1, 0)),
            (&[("ok", 0), ("abnormal", 0)], (1, 0, 0, 1)),
            (&[("ok", 0), ("ok", 1), ("crashed", 2)], (1, 1, 1, 0)),
            // Browser SDKs repeat an update after a deferred first send and on `setUser`.
            (&[("ok", 0), ("ok", 1), ("ok", 1), ("ok", 1)], (1, 1, 0, 0)),
            (&[("ok", 1), ("ok", 1)], (1, 1, 0, 0)),
            (&[("ok", 0), ("ok", 1), ("unhandled", 1)], (1, 1, 0, 0)),
            (&[("ok", 0), ("exited", 2)], (1, 1, 0, 0)),
        ];
        for (updates, expected) in table {
            let payloads: Vec<String> = updates
                .iter()
                .enumerate()
                .map(|(i, (status, errors))| {
                    let init = i == 0;
                    format!(
                        r#"{{"sid":"s1","init":{init},"status":"{status}","errors":{errors},"attrs":{{}}}}"#
                    )
                })
                .collect();
            let payloads: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let acc = accumulate_session_payloads(&payloads);
            assert_eq!(single_session_delta(&acc), expected, "{updates:?}");
        }
    }

    #[test]
    fn init_then_crashed_counts_one_session_one_crashed() {
        let acc = accumulate_session_payloads(&[
            r#"{"sid":"s1","init":true,"status":"ok","errors":0,"attrs":{}}"#,
            r#"{"sid":"s1","status":"crashed","errors":1,"attrs":{}}"#,
        ]);
        assert_eq!(single_session_delta(&acc), (1, 0, 1, 0));
    }

    #[test]
    fn is_failed_classification() {
        assert!(!is_failed(None));
        assert!(!is_failed(Some("ok")));
        assert!(!is_failed(Some("cancelled")));
        assert!(!is_failed(Some("unknown")));
        assert!(is_failed(Some("internal_error")));
        assert!(is_failed(Some("deadline_exceeded")));
    }

    fn txn_event(name: &str, ts: i64, duration: i64, status: Option<&str>) -> StorableEvent {
        let mut e = StorableEvent::new(
            format!("evt-{ts}-{duration}"),
            ItemType::Transaction,
            vec![0],
            7,
            "k".to_string(),
        );
        e.timestamp = ts;
        e.transaction_name = Some(name.to_string());
        e.duration_ms = Some(duration);
        e.trace_status = status.map(str::to_string);
        e
    }

    #[test]
    fn accumulates_transaction_rollup() {
        let mut acc = Accumulators::new();
        acc.accumulate(&txn_event("/api/x", 1000, 100, Some("ok")));
        acc.accumulate(&txn_event("/api/x", 1500, 200, Some("internal_error")));

        let key = (7u64, "/api/x".to_string(), 0i64);
        let delta = acc.transaction_metrics.get(&key).unwrap();
        assert_eq!(delta.count, 2);
        assert_eq!(delta.sum_duration_ms, 300);
        assert_eq!(delta.failed_count, 1);
        assert_eq!(delta.buckets[duration_bucket(100)], 1);
        assert_eq!(delta.buckets[duration_bucket(200)], 1);
        assert_eq!(delta.first_seen, 1000);
        assert_eq!(delta.last_seen, 1500);
    }

    #[test]
    fn counters_saturate_instead_of_overflowing() {
        let mut acc = Accumulators::new();
        for ts in 1000..1003 {
            acc.accumulate(&txn_event("/api/x", ts, i64::MAX, Some("ok")));
        }
        let key = (7u64, "/api/x".to_string(), 0i64);
        assert_eq!(
            acc.transaction_metrics.get(&key).unwrap().sum_duration_ms,
            u64::MAX
        );

        let mut other = Accumulators::new();
        other.accumulate(&txn_event("/api/x", 1002, 1, Some("ok")));
        acc.merge(&other);
        assert_eq!(
            acc.transaction_metrics.get(&key).unwrap().sum_duration_ms,
            u64::MAX
        );

        let huge = SessionBucket {
            release: "r".into(),
            environment: "e".into(),
            started_ts: 1000,
            total: u64::MAX,
            crashed: u64::MAX,
            errored: 1,
            errored_sid: None,
            abnormal: 1,
            did: None,
            is_aggregate: true,
        };
        let mut acc = Accumulators::new();
        acc.accumulate(&session_event("s1", 1000, huge.clone()));
        acc.accumulate(&session_event("s2", 1000, huge));
        let delta = acc.session_aggregates.values().next().unwrap();
        assert_eq!(delta.total, u64::MAX);
        assert_eq!(delta.crashed, u64::MAX);
    }

    #[test]
    fn separate_hour_buckets() {
        let mut acc = Accumulators::new();
        acc.accumulate(&txn_event("/api/x", 100, 50, Some("ok")));
        acc.accumulate(&txn_event("/api/x", 7300, 50, Some("ok")));
        assert_eq!(acc.transaction_metrics.len(), 2);
    }

    #[test]
    fn skips_transaction_without_duration() {
        let mut acc = Accumulators::new();
        let mut e = txn_event("/api/x", 100, 0, Some("ok"));
        e.duration_ms = None;
        acc.accumulate(&e);
        assert!(acc.transaction_metrics.is_empty());
    }

    fn issue_event(id: &str, fp: &str, ts: i64, user: Option<&str>) -> StorableEvent {
        let mut e =
            StorableEvent::new(id.to_string(), ItemType::Event, vec![0], 1, "k".to_string());
        e.fingerprint = Some(fp.to_string());
        e.timestamp = ts;
        e.title = Some(format!("title-{fp}"));
        e.level = Some(Level::Error);
        e.user_identifier = user.map(String::from);
        e
    }

    /// Pins `merge` to `accumulate`: folding a scratch accumulator into an empty one must yield the same rollups as accumulating the events directly.
    #[test]
    fn merge_is_equivalent_to_accumulate() {
        let sess = |id: &str, ts: i64, total: u64, crashed: u64, did: Option<&str>| {
            let mut b = sess_bucket(ts, total, crashed);
            b.did = did.map(String::from);
            session_event(id, ts, b)
        };

        let build = |acc: &mut Accumulators| {
            let mut e1 = issue_event("m1", "fp-a", 100, Some("u1"));
            e1.tags = vec![("browser".into(), "chrome".into())];
            let mut e2 = issue_event("m2", "fp-a", 200, Some("u2"));
            e2.tags = vec![
                ("browser".into(), "chrome".into()),
                ("os".into(), "linux".into()),
            ];
            let mut e3 = issue_event("m3", "fp-b", 150, Some("u1"));
            e1.platform = Some("python".into());
            e3.platform = Some("javascript".into());
            acc.accumulate(&e1);
            acc.accumulate(&e2);
            acc.accumulate(&e3);
            acc.accumulate(&sess("s1", 1000, 5, 1, Some("du1")));
            acc.accumulate(&sess("s2", 1000, 3, 0, Some("du2")));
            acc.accumulate(&txn_event("/api/x", 1000, 100, Some("ok")));
            let mut t = txn_event("/api/x", 1500, 200, Some("internal_error"));
            t.platform = Some("node".into());
            acc.accumulate(&t);
        };

        // Direct accumulate.
        let mut direct = Accumulators::new();
        build(&mut direct);

        // Scratch, then merge into an empty accumulator.
        let mut scratch = Accumulators::new();
        build(&mut scratch);
        let mut merged = Accumulators::new();
        merged.merge(&scratch);

        // Issues.
        assert_eq!(direct.issues.len(), merged.issues.len());
        for (key, d) in &direct.issues {
            let m = merged.issues.get(key).expect("fingerprint present");
            let fp = &key.1;
            assert_eq!(d.event_count, m.event_count, "event_count {fp}");
            assert_eq!(d.first_seen, m.first_seen, "first_seen {fp}");
            assert_eq!(d.last_seen, m.last_seen, "last_seen {fp}");
            assert_eq!(d.title, m.title, "title {fp}");
            assert_eq!(d.level, m.level, "level {fp}");
            assert_eq!(d.has_hll_data, m.has_hll_data, "has_hll_data {fp}");
            assert_eq!(d.hll.count(), m.hll.count(), "hll {fp}");
        }

        // Tags.
        assert_eq!(direct.tags, merged.tags);

        // Sessions.
        assert_eq!(
            direct.session_aggregates.len(),
            merged.session_aggregates.len()
        );
        for (k, d) in &direct.session_aggregates {
            let m = merged
                .session_aggregates
                .get(k)
                .expect("session key present");
            assert_eq!(d.total, m.total);
            assert_eq!(d.crashed, m.crashed);
            assert_eq!(d.errored, m.errored);
            assert_eq!(d.abnormal, m.abnormal);
            assert_eq!(d.first_seen, m.first_seen);
            assert_eq!(d.last_seen, m.last_seen);
            assert_eq!(d.has_user_data, m.has_user_data);
            assert_eq!(d.has_aggregate, m.has_aggregate);
            assert_eq!(d.users_hll.count(), m.users_hll.count());
            assert_eq!(d.users_crashed_hll.count(), m.users_crashed_hll.count());
        }

        // Transactions.
        assert_eq!(
            direct.transaction_metrics.len(),
            merged.transaction_metrics.len()
        );
        for (k, d) in &direct.transaction_metrics {
            let m = merged.transaction_metrics.get(k).expect("txn key present");
            assert_eq!(d.count, m.count);
            assert_eq!(d.sum_duration_ms, m.sum_duration_ms);
            assert_eq!(d.failed_count, m.failed_count);
            assert_eq!(d.buckets, m.buckets);
            assert_eq!(d.first_seen, m.first_seen);
            assert_eq!(d.last_seen, m.last_seen);
            assert_eq!(d.has_user_data, m.has_user_data);
            assert_eq!(d.users_hll.count(), m.users_hll.count());
        }

        // Platforms.
        assert_eq!(direct.platforms, merged.platforms);
        assert_eq!(direct.platforms[&1], "python");
        assert_eq!(direct.platforms[&7], "node");
    }

    /// Merging into an occupied accumulator must combine deltas, matching what accumulating every event into one accumulator would produce.
    #[test]
    fn merge_into_occupied_combines_deltas() {
        let mut base = Accumulators::new();
        base.accumulate(&issue_event("a", "fp", 100, Some("u1")));

        let mut scratch = Accumulators::new();
        scratch.accumulate(&issue_event("b", "fp", 300, Some("u2")));
        base.merge(&scratch);

        let d = base.issues.get(&(1, "fp".to_string())).unwrap();
        assert_eq!(d.event_count, 2);
        assert_eq!(d.first_seen, 100);
        assert_eq!(d.last_seen, 300);
        assert_eq!(d.hll.count(), 2);
    }

    /// The same fingerprint in two projects is two deltas, never one.
    #[test]
    fn same_fingerprint_in_two_projects_stays_separate() {
        let mut acc = Accumulators::new();
        let mut a = issue_event("a", "fp", 100, Some("u1"));
        a.tags = vec![("k".into(), "v".into())];
        let mut b = issue_event("b", "fp", 200, Some("u1"));
        b.project_id = 2;
        b.tags = vec![("k".into(), "v".into())];
        acc.accumulate(&a);
        acc.accumulate(&b);

        assert_eq!(acc.issues.len(), 2);
        assert_eq!(acc.issues[&(1, "fp".to_string())].event_count, 1);
        assert_eq!(acc.issues[&(2, "fp".to_string())].event_count, 1);
        assert_eq!(
            acc.tags[&(1, "fp".to_string(), "k".to_string(), "v".to_string())],
            1
        );
        assert_eq!(
            acc.tags[&(2, "fp".to_string(), "k".to_string(), "v".to_string())],
            1
        );
    }

    fn platform_event(id: &str, project_id: u64, platform: Option<&str>) -> StorableEvent {
        let mut e = StorableEvent::new(
            id.to_string(),
            ItemType::Event,
            vec![0],
            project_id,
            "k".to_string(),
        );
        e.platform = platform.map(String::from);
        e
    }

    #[test]
    fn first_platform_per_project_wins() {
        let mut acc = Accumulators::new();
        acc.accumulate(&platform_event("p1", 1, Some("python")));
        acc.accumulate(&platform_event("p2", 1, Some("native")));
        acc.accumulate(&platform_event("p3", 2, Some("go")));
        assert_eq!(acc.platforms.len(), 2);
        assert_eq!(acc.platforms[&1], "python");
        assert_eq!(acc.platforms[&2], "go");
    }

    #[test]
    fn empty_and_whitespace_platforms_are_ignored() {
        let mut acc = Accumulators::new();
        acc.accumulate(&platform_event("p1", 1, None));
        acc.accumulate(&platform_event("p2", 1, Some("")));
        acc.accumulate(&platform_event("p3", 1, Some("  ")));
        let oversized = "x".repeat(MAX_PLATFORM_LEN + 1);
        acc.accumulate(&platform_event("p3b", 1, Some(&oversized)));
        assert!(acc.platforms.is_empty());
        assert!(acc.is_empty());

        acc.accumulate(&platform_event("p4", 1, Some(" rust ")));
        assert_eq!(acc.platforms[&1], "rust");
    }

    #[test]
    fn merge_keeps_the_earlier_platform() {
        let mut base = Accumulators::new();
        base.accumulate(&platform_event("p1", 1, Some("python")));

        let mut scratch = Accumulators::new();
        scratch.accumulate(&platform_event("p2", 1, Some("native")));
        scratch.accumulate(&platform_event("p3", 2, Some("go")));
        base.merge(&scratch);

        assert_eq!(base.platforms[&1], "python");
        assert_eq!(base.platforms[&2], "go");
    }

    #[test]
    fn transaction_only_event_captures_platform() {
        let mut acc = Accumulators::new();
        let mut e = txn_event("/api/x", 1000, 100, Some("ok"));
        e.platform = Some("node".into());
        assert!(e.fingerprint.is_none());
        acc.accumulate(&e);
        assert_eq!(acc.platforms[&7], "node");
    }

    #[test]
    fn failure_window_is_not_merged_and_needs_a_delta() {
        let mut empty = Accumulators::new();
        assert!(!empty.note_flush_failure());
        assert!(empty.failing_since.is_none());

        let mut scratch = Accumulators::new();
        scratch.accumulate(&issue_event("w1", "fp", 100, None));
        scratch.failing_since = Some(Instant::now() - AGG_FLUSH_GIVE_UP);
        let mut base = Accumulators::new();
        base.merge(&scratch);
        assert!(base.failing_since.is_none());

        assert!(!base.note_flush_failure());
        let since = base.failing_since.expect("window opened");
        let restored = base.clone();
        scratch.failing_since = None;
        base.merge(&scratch);
        assert_eq!(base.failing_since, Some(since));
        assert_eq!(restored.failing_since, Some(since));
        assert_eq!(base.issues[&(1, "fp".to_string())].event_count, 2);
    }

    #[test]
    fn platforms_alone_make_the_accumulator_non_empty() {
        let mut acc = Accumulators::new();
        acc.accumulate(&platform_event("p1", 1, Some("python")));
        assert!(acc.issues.is_empty() && acc.releases.is_empty());
        assert!(!acc.is_empty());
    }
}
