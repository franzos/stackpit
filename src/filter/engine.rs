use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ingest::models::StorableEvent;
use crate::util::sliding_window::SlidingWindow;
use crate::util::throttle::Throttle;

use super::cidr::CidrBlock;

use super::data::FilterData;
use super::glob::glob_match_any;
use super::rules::{FilterAction, FilterRule};
use super::verdict::{DropReason, FilterVerdict};
use super::{contains_ignore_ascii_case, starts_with_ignore_ascii_case};

/// Reason a pre-body-parse filter check rejected a request.
#[derive(Debug)]
pub enum PreFilterReject {
    RateLimited(u32),
    DroppedUserAgent,
    DroppedIp,
}

/// Sliding-window key: the scope that supplied the effective limit, so a
/// per-project limit is shared across all of that project's DSN keys and the
/// global limit is one shared window (not silently multiplied per key).
#[derive(Hash, PartialEq, Eq)]
enum RateScope {
    Key(Box<str>),
    Project(u64),
    Global,
}

/// Immutable lookup data, swapped atomically on reload so readers never see
/// a half-updated state.
struct FilterSnapshot {
    inbound_filters: HashMap<u64, HashSet<String>>,
    message_filters: HashMap<u64, Vec<String>>,
    rate_limits_by_key: HashMap<String, u32>,
    rate_limits_by_project: HashMap<u64, u32>,
    excluded_environments: HashMap<u64, HashSet<String>>,
    release_filters: HashMap<u64, Vec<String>>,
    ua_filters: HashMap<u64, Vec<String>>,
    filter_rules: HashMap<u64, Vec<FilterRule>>,
    ip_blocklist: HashMap<u64, Vec<CidrBlock>>,
}

impl FilterSnapshot {
    fn from_data(data: FilterData) -> Self {
        let mut by_key = HashMap::new();
        let mut by_project = HashMap::new();
        for (compound_key, limit) in data.rate_limits {
            if let Some(key) = compound_key.strip_prefix("key:") {
                by_key.insert(key.to_string(), limit);
            } else if let Some(pid_str) = compound_key.strip_prefix("project:") {
                if let Ok(pid) = pid_str.parse::<u64>() {
                    by_project.insert(pid, limit);
                }
            }
        }

        // Message/release/UA patterns arrive pre-lowercased from load_filter_data.
        Self {
            inbound_filters: data.inbound_filters,
            message_filters: data.message_filters,
            rate_limits_by_key: by_key,
            rate_limits_by_project: by_project,
            excluded_environments: data.excluded_environments,
            release_filters: data.release_filters,
            ua_filters: data.ua_filters,
            filter_rules: data.filter_rules,
            ip_blocklist: data.ip_blocklist,
        }
    }
}

/// Event filter engine (tiered checks by cost/specificity).
///
/// Tiers: 1=fingerprint/inbound/message, 2=rate/ua/environment, 3=rules/IP-blocks.
/// Lock-free snapshots for readers; discarded fingerprints in separate lock.
pub struct FilterEngine {
    snapshot: arc_swap::ArcSwap<FilterSnapshot>,
    /// Separate from snapshot: `(project_id, fingerprint)` keys get added/removed on the fly.
    discarded: RwLock<HashSet<(u64, String)>>,
    /// Per-scope sliding windows.
    rate_windows: dashmap::DashMap<RateScope, SlidingWindow>,
    global_rate_limit: u32,
    global_excluded_environments: Vec<String>,
    /// Pre-lowercased for case-insensitive glob matching.
    global_blocked_user_agents: Vec<String>,
    /// Throttles cleanup of stale rate windows.
    eviction_throttle: Throttle,
}

impl FilterEngine {
    pub fn new(
        initial_data: FilterData,
        global_rate_limit: u32,
        global_excluded_environments: Vec<String>,
        global_blocked_user_agents: Vec<String>,
    ) -> Self {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let discarded = initial_data.discarded.clone();
        Self {
            snapshot: arc_swap::ArcSwap::new(Arc::new(FilterSnapshot::from_data(initial_data))),
            discarded: RwLock::new(discarded),
            rate_windows: dashmap::DashMap::new(),
            global_rate_limit,
            global_excluded_environments,
            global_blocked_user_agents: global_blocked_user_agents
                .into_iter()
                .map(|s| s.to_lowercase())
                .collect(),
            eviction_throttle: Throttle::with_last(now_secs),
        }
    }

    /// Swap in new filter data, regardless of source.
    pub fn apply_data(&self, data: FilterData) {
        *self.discarded.write() = data.discarded.clone();
        let new_snapshot = Arc::new(FilterSnapshot::from_data(data));
        self.snapshot.store(new_snapshot);
    }

    /// Lock-free load of the current snapshot; checks run against immutable data.
    fn snapshot(&self) -> Arc<FilterSnapshot> {
        self.snapshot.load_full()
    }

    // Tier 1: event-level check (after parse, before writer)

    /// Run an event through all filter tiers.
    pub fn check(&self, event: &StorableEvent) -> FilterVerdict {
        // Fingerprint discard has its own lock, separate from the snapshot.
        if let Some(ref fp) = event.fingerprint {
            if self
                .discarded
                .read()
                .contains(&(event.project_id, fp.clone()))
            {
                return FilterVerdict::Drop {
                    reason: DropReason::DiscardedFingerprint,
                };
            }
        }

        let snap = self.snapshot();

        if let Some(filters) = snap.inbound_filters.get(&event.project_id) {
            if filters.contains("browser_extensions") {
                if let Some(ref title) = event.title {
                    if contains_ignore_ascii_case(title, "chrome-extension://")
                        || contains_ignore_ascii_case(title, "moz-extension://")
                        || contains_ignore_ascii_case(title, "safari-extension://")
                    {
                        return FilterVerdict::Drop {
                            reason: DropReason::BrowserExtension,
                        };
                    }
                }
            }

            if filters.contains("localhost") {
                let local_server = event.server_name.as_deref().is_some_and(|sn| {
                    sn.eq_ignore_ascii_case("localhost")
                        || sn == "127.0.0.1"
                        || sn == "::1"
                        || starts_with_ignore_ascii_case(sn, "192.168.")
                        || starts_with_ignore_ascii_case(sn, "10.")
                });
                if event.from_localhost || local_server {
                    return FilterVerdict::Drop {
                        reason: DropReason::Localhost,
                    };
                }
            }
        }

        if let Some(ref title) = event.title {
            if let Some(patterns) = snap.message_filters.get(&event.project_id) {
                if glob_match_any(patterns, title) {
                    return FilterVerdict::Drop {
                        reason: DropReason::MessageFilter,
                    };
                }
            }
        }

        // Global excludes take precedence over per-project.
        if let Some(ref env) = event.environment {
            for excluded in &self.global_excluded_environments {
                if excluded.eq_ignore_ascii_case(env) {
                    return FilterVerdict::Drop {
                        reason: DropReason::ExcludedEnvironment,
                    };
                }
            }
            if let Some(set) = snap.excluded_environments.get(&event.project_id) {
                if set.contains(env) {
                    return FilterVerdict::Drop {
                        reason: DropReason::ExcludedEnvironment,
                    };
                }
            }
        }

        if let Some(ref release) = event.release {
            if let Some(patterns) = snap.release_filters.get(&event.project_id) {
                if glob_match_any(patterns, release) {
                    return FilterVerdict::Drop {
                        reason: DropReason::ReleaseFilter,
                    };
                }
            }
        }

        if let Some(rules) = snap.filter_rules.get(&event.project_id) {
            for rule in rules {
                if rule.matches(event) {
                    match rule.action {
                        FilterAction::Drop => {
                            return FilterVerdict::Drop {
                                reason: DropReason::FilterRule,
                            };
                        }
                        FilterAction::Sample => {
                            if let Some(rate) = rule.sample_rate {
                                let hash =
                                    crate::ingest::fingerprint::fnv1a_64(event.event_id.as_bytes());
                                let normalized = (hash as f64) / (u64::MAX as f64);
                                if normalized > rate {
                                    return FilterVerdict::Drop {
                                        reason: DropReason::Sampled,
                                    };
                                }
                            }
                        }
                    }
                }
            }
        }

        FilterVerdict::Accept
    }

    // Tier 2: rate limiting (before body parse)

    /// Returns `Err(retry_after_secs)` if the key is over its limit.
    #[cfg(test)]
    pub fn check_rate_limit(&self, public_key: &str, project_id: u64) -> Result<(), u32> {
        let snap = self.snapshot();
        self.check_rate_limit_with_snap(public_key, project_id, &snap)
    }

    /// Rate check against a pre-acquired snapshot, avoiding a second load.
    fn check_rate_limit_with_snap(
        &self,
        public_key: &str,
        project_id: u64,
        snap: &FilterSnapshot,
    ) -> Result<(), u32> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Priority: per-key > per-project > global. The window is keyed by
        // whichever scope supplied the limit.
        let (limit, scope) = if let Some(&limit) = snap.rate_limits_by_key.get(public_key) {
            (limit, RateScope::Key(Box::from(public_key)))
        } else if let Some(&limit) = snap.rate_limits_by_project.get(&project_id) {
            (limit, RateScope::Project(project_id))
        } else {
            (self.global_rate_limit, RateScope::Global)
        };

        if limit == 0 {
            return Ok(());
        }

        // Scope the entry guard: the RefMut holds a shard write lock and
        // evict_stale_rate_windows -> retain() locks every shard; dropping it
        // first avoids a self-deadlock on the non-reentrant locks.
        {
            let mut window = self
                .rate_windows
                .entry(scope)
                .or_insert_with(SlidingWindow::new);
            window.advance(now_secs);

            if window.count() >= limit {
                let retry_after = 60u32;
                return Err(retry_after);
            }

            // Check+increment must be atomic under the entry guard.
            window.increment(now_secs);
        }

        self.evict_stale_rate_windows(now_secs);

        Ok(())
    }

    /// Cleans up stale rate windows every ~60s; rotating keys cause unbounded
    /// growth, so also hard-cap at 100k entries.
    fn evict_stale_rate_windows(&self, now_secs: u64) {
        if !self.eviction_throttle.allow(now_secs, 60) {
            return;
        }

        self.rate_windows
            .retain(|_, window| now_secs.saturating_sub(window.current_second) < 120);

        // Still too many: use a tighter cutoff.
        if self.rate_windows.len() > 100_000 {
            tracing::warn!(
                "rate_windows has {} entries after time eviction, pruning oldest",
                self.rate_windows.len()
            );
            self.rate_windows
                .retain(|_, window| now_secs.saturating_sub(window.current_second) < 30);
        }
    }

    // Tier 2: user-agent check (before body parse)

    /// Drops health-check bots and user-agents matching project or global patterns.
    #[cfg(test)]
    pub fn check_user_agent(&self, user_agent: &str, project_id: u64) -> FilterVerdict {
        let snap = self.snapshot();
        self.check_user_agent_with_snap(user_agent, project_id, &snap)
    }

    fn check_user_agent_with_snap(
        &self,
        user_agent: &str,
        project_id: u64,
        snap: &FilterSnapshot,
    ) -> FilterVerdict {
        // Health check probes are always dropped, no config needed.
        if starts_with_ignore_ascii_case(user_agent, "kube-probe/")
            || starts_with_ignore_ascii_case(user_agent, "elb-healthchecker/")
            || user_agent.eq_ignore_ascii_case("consul health check")
        {
            return FilterVerdict::Drop {
                reason: DropReason::HealthCheckUserAgent,
            };
        }

        if glob_match_any(&self.global_blocked_user_agents, user_agent) {
            return FilterVerdict::Drop {
                reason: DropReason::BlockedUserAgent,
            };
        }

        if let Some(patterns) = snap.ua_filters.get(&project_id) {
            if glob_match_any(patterns, user_agent) {
                return FilterVerdict::Drop {
                    reason: DropReason::BlockedUserAgent,
                };
            }
        }

        FilterVerdict::Accept
    }

    // Tier 3: IP check

    /// Match client IP against per-project CIDR blocklists; unparseable IPs fail open.
    #[cfg(test)]
    pub fn check_ip(&self, ip_str: &str, project_id: u64) -> FilterVerdict {
        let snap = self.snapshot();
        self.check_ip_with_snap(ip_str, project_id, &snap)
    }

    fn check_ip_with_snap(
        &self,
        ip_str: &str,
        project_id: u64,
        snap: &FilterSnapshot,
    ) -> FilterVerdict {
        let ip: IpAddr = match ip_str.parse() {
            Ok(ip) => ip,
            Err(_) => return FilterVerdict::Accept,
        };

        if let Some(blocks) = snap.ip_blocklist.get(&project_id) {
            for block in blocks {
                if block.contains_addr(ip) {
                    return FilterVerdict::Drop {
                        reason: DropReason::IpBlocked,
                    };
                }
            }
        }

        FilterVerdict::Accept
    }

    // Combined pre-body-parse filter (UA + IP + rate limit, one snapshot)

    /// Cheap checks before parsing the body; the rate limit is last so blocked requests don't spend it.
    pub fn pre_filter_check(
        &self,
        public_key: &str,
        project_id: u64,
        user_agent: Option<&str>,
        client_ip: Option<&str>,
    ) -> Result<(), PreFilterReject> {
        let snap = self.snapshot();

        if let Some(ua) = user_agent {
            if self
                .check_user_agent_with_snap(ua, project_id, &snap)
                .is_drop()
            {
                return Err(PreFilterReject::DroppedUserAgent);
            }
        }

        if let Some(ip_str) = client_ip {
            if self.check_ip_with_snap(ip_str, project_id, &snap).is_drop() {
                return Err(PreFilterReject::DroppedIp);
            }
        }

        if let Err(retry_after) = self.check_rate_limit_with_snap(public_key, project_id, &snap) {
            return Err(PreFilterReject::RateLimited(retry_after));
        }

        Ok(())
    }

    // Cache mutation helpers

    /// Mark an issue as discarded; future events with that fingerprint in that project get dropped.
    pub fn add_discarded_fingerprint(&self, project_id: u64, fingerprint: &str) {
        self.discarded
            .write()
            .insert((project_id, fingerprint.to_string()));
    }

    /// Un-discard an issue so its events pass again.
    pub fn remove_discarded_fingerprint(&self, project_id: u64, fingerprint: &str) {
        self.discarded
            .write()
            .remove(&(project_id, fingerprint.to_string()));
    }

    #[cfg(test)]
    fn backdate_eviction_throttle(&mut self, last_secs: u64) {
        self.eviction_throttle = Throttle::with_last(last_secs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::models::StorableEvent;

    fn make_test_event() -> StorableEvent {
        StorableEvent {
            public_key: "testkey".to_string(),
            timestamp: 0,
            title: Some("test error".to_string()),
            payload: vec![],
            ..StorableEvent::test_default("test-event-id")
        }
    }

    fn empty_engine() -> FilterEngine {
        FilterEngine::new(FilterData::default(), 0, vec![], vec![])
    }

    #[test]
    fn check_discarded_fingerprint() {
        let mut data = FilterData::default();
        data.discarded.insert((1, "fp123".to_string()));
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.project_id = 1;
        event.fingerprint = Some("fp123".to_string());
        assert!(engine.check(&event).is_drop());

        // Same fingerprint in another project is a different issue.
        event.project_id = 2;
        assert!(!engine.check(&event).is_drop());
        event.project_id = 1;

        event.fingerprint = Some("other".to_string());
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_browser_extension_filter() {
        let mut data = FilterData::default();
        data.inbound_filters
            .entry(1)
            .or_default()
            .insert("browser_extensions".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.title = Some("Error in chrome-extension://abc123/content.js".to_string());
        assert!(engine.check(&event).is_drop());

        event.title = Some("Normal error".to_string());
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_localhost_filter() {
        let mut data = FilterData::default();
        data.inbound_filters
            .entry(1)
            .or_default()
            .insert("localhost".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.server_name = Some("localhost".to_string());
        assert!(engine.check(&event).is_drop());

        event.server_name = Some("192.168.1.50".to_string());
        assert!(engine.check(&event).is_drop());

        event.server_name = Some("prod-web-01".to_string());
        assert!(!engine.check(&event).is_drop());

        event.server_name = None;
        assert!(!engine.check(&event).is_drop());
        event.from_localhost = true;
        assert!(engine.check(&event).is_drop());
    }

    #[test]
    fn check_message_filter() {
        let mut data = FilterData::default();
        data.message_filters
            .entry(1)
            .or_default()
            .push("*timeout*".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.title = Some("Connection timeout error".to_string());
        assert!(engine.check(&event).is_drop());

        event.title = Some("NullPointerException".to_string());
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_user_agent_builtin() {
        let engine = empty_engine();

        assert!(engine.check_user_agent("kube-probe/1.27", 1).is_drop());
        assert!(engine
            .check_user_agent("ELB-HealthChecker/2.0", 1)
            .is_drop());
        assert!(engine.check_user_agent("Consul Health Check", 1).is_drop());
        assert!(!engine.check_user_agent("Mozilla/5.0", 1).is_drop());
    }

    #[test]
    fn blocked_requests_do_not_spend_the_rate_limit() {
        let mut data = FilterData::default();
        data.ip_blocklist
            .insert(1, vec![CidrBlock::parse("10.0.0.0/8").unwrap()]);
        let engine = FilterEngine::new(data, 5, vec![], vec![]);

        for _ in 0..5 {
            assert!(matches!(
                engine.pre_filter_check("testkey", 1, None, Some("10.1.1.1")),
                Err(PreFilterReject::DroppedIp)
            ));
        }
        assert!(engine
            .pre_filter_check("testkey", 1, None, Some("8.8.8.8"))
            .is_ok());
    }

    #[test]
    fn rate_limiter_allows_under_limit() {
        let engine = FilterEngine::new(FilterData::default(), 100, vec![], vec![]);

        for _ in 0..99 {
            assert!(engine.check_rate_limit("testkey", 1).is_ok());
        }
    }

    #[test]
    fn rate_limiter_blocks_over_limit() {
        let engine = FilterEngine::new(FilterData::default(), 5, vec![], vec![]);

        for _ in 0..5 {
            assert!(engine.check_rate_limit("testkey", 1).is_ok());
        }
        assert!(engine.check_rate_limit("testkey", 1).is_err());
    }

    // Guards against the entry-guard-held-across-retain reentrant deadlock.
    // Two keys/projects: the global limit is one shared window.
    #[test]
    fn rate_limit_eviction_does_not_deadlock() {
        let mut engine = FilterEngine::new(FilterData::default(), 5, vec![], vec![]);
        // Backdate the throttle so eviction's `allow(now, 60)` fires on the first call.
        engine.backdate_eviction_throttle(0);

        for _ in 0..3 {
            assert!(engine.check_rate_limit("key-a", 1).is_ok());
        }
        for _ in 0..2 {
            assert!(engine.check_rate_limit("key-b", 2).is_ok());
        }
        assert!(engine.check_rate_limit("key-c", 3).is_err());
    }

    // Per-project and per-key limits drive the same eviction path as the global
    // limit; guard the reentrant-deadlock fix on those branches too. Two keys:
    // a project limit is shared across the project's DSN keys.
    #[test]
    fn rate_limit_eviction_does_not_deadlock_per_project() {
        let mut data = FilterData::default();
        data.rate_limits.insert("project:1".to_string(), 5);
        let mut engine = FilterEngine::new(data, 0, vec![], vec![]);
        engine.backdate_eviction_throttle(0);

        for _ in 0..3 {
            assert!(engine.check_rate_limit("key-a", 1).is_ok());
        }
        for _ in 0..2 {
            assert!(engine.check_rate_limit("key-b", 1).is_ok());
        }
        assert!(engine.check_rate_limit("key-a", 1).is_err());
    }

    #[test]
    fn rate_limit_eviction_does_not_deadlock_per_key() {
        let mut data = FilterData::default();
        data.rate_limits.insert("key:testkey".to_string(), 5);
        let mut engine = FilterEngine::new(data, 0, vec![], vec![]);
        engine.backdate_eviction_throttle(0);

        for _ in 0..5 {
            assert!(engine.check_rate_limit("testkey", 1).is_ok());
        }
        assert!(engine.check_rate_limit("testkey", 1).is_err());
    }

    #[test]
    fn project_rate_limit_scoped_to_project() {
        let mut data = FilterData::default();
        data.rate_limits.insert("project:1".to_string(), 5);
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        for _ in 0..5 {
            assert!(engine.check_rate_limit("key-a", 1).is_ok());
        }
        assert!(engine.check_rate_limit("key-b", 1).is_err());
        // Another project has no limit (global is 0 = unlimited).
        assert!(engine.check_rate_limit("key-a", 2).is_ok());
    }

    #[test]
    fn per_key_rate_limit_stays_per_key() {
        let mut data = FilterData::default();
        data.rate_limits.insert("key:limited".to_string(), 5);
        data.rate_limits.insert("project:1".to_string(), 5);
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        for _ in 0..5 {
            assert!(engine.check_rate_limit("limited", 1).is_ok());
        }
        assert!(engine.check_rate_limit("limited", 1).is_err());
        // The per-key window didn't consume the project's budget.
        for _ in 0..5 {
            assert!(engine.check_rate_limit("other", 1).is_ok());
        }
        assert!(engine.check_rate_limit("other", 1).is_err());
    }

    #[test]
    fn rate_limiter_zero_means_unlimited() {
        let engine = empty_engine();

        for _ in 0..1000 {
            assert!(engine.check_rate_limit("testkey", 1).is_ok());
        }
    }

    #[test]
    fn check_release_filter() {
        let mut data = FilterData::default();
        data.release_filters
            .entry(1)
            .or_default()
            .push("1.0.*".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.release = Some("1.0.3".to_string());
        assert!(engine.check(&event).is_drop());

        event.release = Some("2.0.0".to_string());
        assert!(!engine.check(&event).is_drop());

        event.release = None;
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_excluded_environment_global() {
        let engine = FilterEngine::new(
            FilterData::default(),
            0,
            vec!["development".to_string(), "test".to_string()],
            vec![],
        );

        let mut event = make_test_event();
        event.environment = Some("development".to_string());
        assert!(engine.check(&event).is_drop());

        event.environment = Some("DEVELOPMENT".to_string());
        assert!(engine.check(&event).is_drop());

        event.environment = Some("production".to_string());
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_excluded_environment_per_project() {
        let mut data = FilterData::default();
        data.excluded_environments
            .entry(1)
            .or_default()
            .insert("staging".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.environment = Some("staging".to_string());
        assert!(engine.check(&event).is_drop());

        event.environment = Some("production".to_string());
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_ip_blocklist() {
        let mut data = FilterData::default();
        data.ip_blocklist
            .entry(1)
            .or_default()
            .push(CidrBlock::parse("10.0.0.0/8").unwrap());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        assert!(engine.check_ip("10.1.2.3", 1).is_drop());
        assert!(!engine.check_ip("192.168.1.1", 1).is_drop());
        // Fail-open on address family mismatch.
        assert!(!engine.check_ip("::1", 1).is_drop());
        // Different project must not match.
        assert!(!engine.check_ip("10.1.2.3", 999).is_drop());
    }

    #[test]
    fn check_global_blocked_user_agent() {
        let engine = FilterEngine::new(
            FilterData::default(),
            0,
            vec![],
            vec!["*Bot*".to_string(), "curl/*".to_string()],
        );

        assert!(engine.check_user_agent("Googlebot/2.1", 1).is_drop());
        assert!(engine.check_user_agent("curl/7.68", 1).is_drop());
        assert!(!engine.check_user_agent("Mozilla/5.0", 1).is_drop());
    }

    #[test]
    fn check_per_project_user_agent() {
        let mut data = FilterData::default();
        data.ua_filters
            .entry(1)
            .or_default()
            .push("*scrapy*".to_string());
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        assert!(engine.check_user_agent("Scrapy/2.5", 1).is_drop());
        // Different project must not match.
        assert!(!engine.check_user_agent("Scrapy/2.5", 2).is_drop());
    }

    #[test]
    fn apply_data_replaces_snapshot() {
        let engine = empty_engine();

        let mut event = make_test_event();
        event.fingerprint = Some("fp-test".to_string());
        assert!(!engine.check(&event).is_drop());

        let mut data = FilterData::default();
        data.discarded.insert((1, "fp-test".to_string()));
        engine.apply_data(data);

        assert!(engine.check(&event).is_drop());
    }

    #[test]
    fn add_remove_discarded_fingerprint() {
        let engine = empty_engine();

        let mut event = make_test_event();
        event.project_id = 1;
        event.fingerprint = Some("dynamic-fp".to_string());

        assert!(!engine.check(&event).is_drop());

        engine.add_discarded_fingerprint(1, "dynamic-fp");
        assert!(engine.check(&event).is_drop());

        engine.remove_discarded_fingerprint(1, "dynamic-fp");
        assert!(!engine.check(&event).is_drop());
    }

    #[test]
    fn check_custom_filter_rule_drop() {
        use super::super::rules::{FilterAction, FilterField, FilterOperator, FilterRule};

        let mut data = FilterData::default();
        data.filter_rules.entry(1).or_default().push(FilterRule {
            field: FilterField::Level,
            operator: FilterOperator::Equals,
            value: "debug".to_string(),
            action: FilterAction::Drop,
            sample_rate: None,
        });
        let engine = FilterEngine::new(data, 0, vec![], vec![]);

        let mut event = make_test_event();
        event.level = Some(crate::ingest::models::Level::Debug);
        assert!(engine.check(&event).is_drop());

        event.level = Some(crate::ingest::models::Level::Error);
        assert!(!engine.check(&event).is_drop());
    }
}
