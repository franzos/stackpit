use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use metrics_exporter_prometheus::PrometheusHandle;
use tokio_util::sync::CancellationToken;

use crate::config::Resolved;
use crate::db::DbPool;
use crate::filter::FilterEngine;
use crate::util::stats::DiscardStats;

/// Log panics; do not restart (visibility over silent retry).
pub fn supervise<F>(name: &'static str, fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(fut);
    tokio::spawn(async move {
        match handle.await {
            Ok(()) => tracing::debug!("background task {name} exited cleanly"),
            Err(e) if e.is_panic() => {
                tracing::error!("background task {name} panicked — not restarted");
            }
            Err(e) if e.is_cancelled() => {
                tracing::debug!("background task {name} cancelled");
            }
            Err(e) => tracing::warn!("background task {name} join error: {e}"),
        }
    });
}

/// Sourcemaps follow the errors retention; `None` keeps them forever.
fn sourcemap_max_age_secs(policy: &Resolved) -> Option<i64> {
    policy.errors.map(|d| i64::from(d) * 86400)
}

pub fn spawn_retention_task(pool: DbPool, policy: Resolved, cancel: CancellationToken) {
    supervise("retention", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            }
            match crate::queries::retention::run_sweep(&pool, &policy).await {
                Ok(n) if n > 0 => tracing::info!("retention cleanup: deleted {n} old rows"),
                Ok(_) => {}
                Err(e) => tracing::warn!("retention cleanup error: {e}"),
            }
            match crate::ingest::sourcemap::cleanup_stale_chunks(&pool, 86400).await {
                Ok(n) if n > 0 => tracing::info!("chunk cleanup: deleted {n} stale chunks"),
                Ok(_) => {}
                Err(e) => tracing::warn!("chunk cleanup error: {e}"),
            }
            if let Some(sm_max_age) = sourcemap_max_age_secs(&policy) {
                match crate::ingest::sourcemap::cleanup_old_sourcemaps(&pool, sm_max_age).await {
                    Ok(n) if n > 0 => {
                        tracing::info!("sourcemap cleanup: deleted {n} old sourcemaps")
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("sourcemap cleanup error: {e}"),
                }
            }
        }
    });
}

pub fn spawn_discard_stats_task(
    pool: DbPool,
    discard_stats: Arc<DiscardStats>,
    cancel: CancellationToken,
) {
    supervise("discard_stats", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            if let Err(e) = discard_stats.flush(&pool).await {
                tracing::warn!("discard stats flush error: {e}");
            }
        }
    });
}

/// Hourly purge of expired OIDC grants, revocation markers, and JTI rows.
pub fn spawn_oidc_cleanup_task(pool: DbPool, refresh_max_ttl_secs: i64, cancel: CancellationToken) {
    supervise("oidc_cleanup", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            }
            let now = chrono::Utc::now().timestamp();
            match crate::oidc::grants::purge_expired(&pool, now, refresh_max_ttl_secs).await {
                Ok(n) if n > 0 => tracing::info!("oidc cleanup: purged {n} expired grants"),
                Ok(_) => {}
                Err(e) => tracing::warn!("oidc grants purge error: {e}"),
            }
            match crate::oidc::revocations::purge_expired(&pool, now).await {
                Ok(n) if n > 0 => {
                    tracing::info!("oidc cleanup: purged {n} expired revocation/jti rows")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("oidc revocations purge error: {e}"),
            }
        }
    });
}

/// Keep SQLite's planner statistics current. Runs before the first sleep so a
/// database that has never been analysed -- every install, since migrations
/// don't produce statistics -- gets them at boot rather than an hour in.
pub fn spawn_analyze_task(pool: DbPool, cancel: CancellationToken) {
    supervise("analyze", async move {
        let _pool = pool;
        loop {
            #[cfg(feature = "sqlite")]
            if let Err(e) = crate::db::sqlite_analyze(&_pool).await {
                tracing::warn!("ANALYZE error: {e}");
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            }
        }
    });
}

pub fn spawn_wal_checkpoint_task(pool: DbPool, cancel: CancellationToken) {
    supervise("wal_checkpoint", async move {
        let _pool = pool;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
            #[cfg(feature = "sqlite")]
            if let Err(e) = crate::db::sqlite_pragma(&_pool, "PRAGMA wal_checkpoint(PASSIVE)").await
            {
                tracing::warn!("WAL checkpoint error: {e}");
            }
        }
    });
}

/// Drains recorded histogram samples, which otherwise accumulate until a scrape.
pub fn spawn_metrics_upkeep(handle: PrometheusHandle, cancel: CancellationToken) {
    supervise("metrics_upkeep", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            handle.run_upkeep();
        }
    });
}

pub fn spawn_filter_reload(
    pool: DbPool,
    engine: Arc<FilterEngine>,
    every: Duration,
    cancel: CancellationToken,
) {
    supervise("filter_reload", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(every) => {}
            }
            crate::filter::admin::reload(&pool, &engine).await;
        }
    });
}

pub fn spawn_digest_task(
    pool: DbPool,
    notify_tx: tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>,
    cancel: CancellationToken,
) {
    supervise("digest", async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
            run_digest_cycle(&pool, &notify_tx, &cancel).await;
        }
    });
}

/// Waits for room in the notification channel; `false` if it closed or shutdown cancelled the wait.
async fn send_digest(
    notify_tx: &tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>,
    event: crate::notify::NotificationEvent,
    cancel: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            tracing::warn!("digest: notification not sent (shutting down)");
            false
        }
        sent = notify_tx.send(event) => match sent {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("digest: notification not sent (channel closed): {e}");
                false
            }
        },
    }
}

async fn run_digest_cycle(
    pool: &DbPool,
    notify_tx: &tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>,
    cancel: &CancellationToken,
) {
    let now = chrono::Utc::now().timestamp();

    let schedules = match crate::queries::alerts::list_due_digests(pool, now).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("digest: failed to query schedules: {e}");
            return;
        }
    };

    for schedule in &schedules {
        let period_start = schedule.last_sent;
        let period_end = now;

        let projects = match crate::queries::alerts::build_digest_data(
            pool,
            period_start,
            period_end,
            schedule.org_id,
            schedule.project_id,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "digest: failed to build data for schedule {}: {e}",
                    schedule.id
                );
                continue;
            }
        };

        if projects.is_empty() {
            // Advance last_sent so we don't keep re-checking the same empty period.
            if let Err(e) =
                crate::queries::alerts::update_digest_last_sent(pool, schedule.id, now).await
            {
                tracing::warn!("digest: failed to update last_sent: {e}");
            }
            continue;
        }

        let mut all_sent = true;
        if let Some(project_id) = schedule.project_id {
            let event = crate::notify::NotificationEvent {
                trigger: crate::notify::NotifyTrigger::Digest,
                project_id,
                fingerprint: String::new(),
                title: Some("Digest summary".to_string()),
                level: None,
                environment: None,
                environments: Vec::new(),
                event_id: String::new(),
                message_id: crate::notify::new_message_id(),
                digest: Some(crate::notify::DigestPayload {
                    period_start,
                    period_end,
                    projects,
                    sample: false,
                }),
            };
            all_sent = send_digest(notify_tx, event, cancel).await;
        } else {
            // Channels resolve per project (get_active_for_project), so each
            // event carries only its own project's data, never the whole org's.
            for project in projects {
                let event = crate::notify::NotificationEvent {
                    trigger: crate::notify::NotifyTrigger::Digest,
                    project_id: project.project_id,
                    fingerprint: String::new(),
                    title: Some(format!(
                        "Digest: {} new issues, {} events",
                        project.new_issues.len(),
                        project.total_events
                    )),
                    level: None,
                    environment: None,
                    environments: Vec::new(),
                    event_id: String::new(),
                    message_id: crate::notify::new_message_id(),
                    digest: Some(crate::notify::DigestPayload {
                        period_start,
                        period_end,
                        projects: vec![project],
                        sample: false,
                    }),
                };
                if !send_digest(notify_tx, event, cancel).await {
                    all_sent = false;
                    break;
                }
            }
        }

        if !all_sent {
            return;
        }
        if let Err(e) =
            crate::queries::alerts::update_digest_last_sent(pool, schedule.id, now).await
        {
            tracing::warn!("digest: failed to update last_sent: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{run_digest_cycle, sourcemap_max_age_secs, CancellationToken};
    use crate::config::Resolved;
    use crate::queries::test_helpers::{insert_test_event, insert_test_issue, open_test_db};

    #[test]
    fn sourcemap_max_age_follows_errors_retention() {
        let mut policy = Resolved::uniform(0);
        policy.base = Some(30);
        assert_eq!(sourcemap_max_age_secs(&policy), None);
        policy.errors = Some(7);
        assert_eq!(sourcemap_max_age_secs(&policy), Some(7 * 86400));
    }

    /// Two active projects under org 1 and an org-wide digest schedule that is due.
    async fn seed_org_digest(pool: &crate::db::DbPool) -> i64 {
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO projects (project_id, name, status)
             VALUES (1, 'Project A', 'active'), (2, 'Project B', 'active')",
        )
        .execute(pool)
        .await
        .unwrap();
        for (pid, eid, fp, title) in [(1, "e1", "fp-a", "Error A"), (2, "e2", "fp-b", "Error B")] {
            insert_test_event(
                pool,
                eid,
                pid,
                now - 100,
                Some(fp),
                Some("error"),
                Some(title),
            )
            .await;
            insert_test_issue(
                pool,
                fp,
                pid,
                Some(title),
                Some("error"),
                now - 100,
                now - 100,
                1,
                "unresolved",
            )
            .await;
        }
        let id = crate::queries::alerts::create_digest_schedule(pool, 1, None, 3600)
            .await
            .unwrap();
        sqlx::query(crate::db::sql!(
            "UPDATE digest_schedules SET last_sent = 0 WHERE id = ?1"
        ))
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn last_sent(pool: &crate::db::DbPool, id: i64) -> i64 {
        crate::queries::alerts::get_digest_schedule(pool, id)
            .await
            .unwrap()
            .unwrap()
            .last_sent
    }

    #[tokio::test]
    async fn filter_reload_picks_up_a_fingerprint_discarded_in_the_database() {
        let pool = open_test_db().await;
        let engine = std::sync::Arc::new(crate::filter::FilterEngine::new(
            crate::filter::FilterData::default(),
            0,
            vec![],
            vec![],
        ));
        let mut event = crate::ingest::models::StorableEvent::test_default("e1");
        event.project_id = 1;
        event.fingerprint = Some("fp-a".to_string());
        assert!(!engine.check(&event).is_drop());

        let cancel = CancellationToken::new();
        super::spawn_filter_reload(
            pool.clone(),
            engine.clone(),
            std::time::Duration::from_millis(10),
            cancel.child_token(),
        );
        crate::queries::filters::discard_fingerprint(&pool, "fp-a", 1)
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !engine.check(&event).is_drop() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the engine must drop the discarded fingerprint");
        cancel.cancel();
    }

    #[tokio::test]
    async fn global_digest_events_are_scoped_per_project() {
        let pool = open_test_db().await;
        seed_org_digest(&pool).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        run_digest_cycle(&pool, &tx, &CancellationToken::new()).await;
        drop(tx);

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert_eq!(events.len(), 2, "one event per project with activity");
        for ev in &events {
            let digest = ev.digest.as_ref().expect("digest payload present");
            assert_eq!(
                digest.projects.len(),
                1,
                "payload must contain only the event's own project"
            );
            assert_eq!(digest.projects[0].project_id, ev.project_id);
        }
    }

    #[tokio::test]
    async fn digest_waits_for_a_full_channel() {
        let pool = open_test_db().await;
        let id = seed_org_digest(&pool).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::notify::NotificationEvent>(1);
        let consumer = tokio::spawn(async move {
            let mut got = Vec::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                match rx.recv().await {
                    Some(ev) => got.push(ev.project_id),
                    None => return got,
                }
            }
        });
        run_digest_cycle(&pool, &tx, &CancellationToken::new()).await;
        drop(tx);

        let mut got = consumer.await.unwrap();
        got.sort_unstable();
        assert_eq!(got, vec![1, 2], "every project's digest must arrive");
        assert!(last_sent(&pool, id).await > 0);
    }

    #[tokio::test]
    async fn closed_channel_does_not_advance_last_sent() {
        let pool = open_test_db().await;
        let id = seed_org_digest(&pool).await;

        let (tx, rx) = tokio::sync::mpsc::channel(16);
        drop(rx);
        run_digest_cycle(&pool, &tx, &CancellationToken::new()).await;

        assert_eq!(last_sent(&pool, id).await, 0);
    }

    #[tokio::test]
    async fn shutdown_cancels_a_blocked_digest_send() {
        let pool = open_test_db().await;
        let id = seed_org_digest(&pool).await;

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            stop.cancel();
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_digest_cycle(&pool, &tx, &cancel),
        )
        .await
        .expect("a full channel must not hold up shutdown");

        assert_eq!(last_sent(&pool, id).await, 0);
    }
}
