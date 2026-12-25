mod accumulator;
mod aggregation;
mod alerting;
mod flush;
mod handle;
pub(crate) mod msg;

pub use handle::WriterHandle;
pub use msg::WriteMsg;

use crate::db::DbPool;
use crate::util::stats::IngestStats;
use anyhow::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use accumulator::Accumulators;
#[cfg(test)]
use accumulator::BATCH_SIZE;
use flush::flush_aggregation;
#[cfg(all(feature = "sqlite", not(feature = "postgres")))]
use flush::flush_batch;
use msg::msg_bytes;
use msg::WriteMsg::*;

/// Total queued-message capacity, split evenly across writer tasks.
const TOTAL_QUEUE_CAPACITY: usize = 50_000;

/// Backoff ladder for re-flushing a failed batch (doubles per failure); the
/// batch is dropped only once a retry at the cap also fails (~12.5s outage).
const RETRY_BACKOFF_INITIAL: std::time::Duration = std::time::Duration::from_millis(500);
const RETRY_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(5);

/// Run CPU-bound work via `block_in_place` only on a multi-thread runtime;
/// it panics on a current-thread runtime, so run inline there instead.
pub(crate) fn block_in_place_if_multi_thread<R>(f: impl FnOnce() -> R) -> R {
    let multi_thread = tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi_thread {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

pub async fn spawn(
    pool: DbPool,
    notify_tx: Option<tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>>,
    ingest_stats: Arc<IngestStats>,
    writers: usize,
    batch_size: usize,
) -> Result<(WriterHandle, tokio::task::JoinHandle<()>)> {
    use tracing::Instrument;

    let writers = writers.max(1);
    let batch_size = batch_size.max(1);
    let capacity = (TOTAL_QUEUE_CAPACITY / writers).max(1024);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let shutdown = tokio_util::sync::CancellationToken::new();

    let mut senders = Vec::with_capacity(writers);
    let mut loops = Vec::with_capacity(writers + 1);

    // SQLite: combined loop(s) — inserts and aggregation share one transaction
    // where possible, riding the same write connection.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    for i in 0..writers {
        let (tx, rx) = tokio::sync::mpsc::channel::<WriteMsg>(capacity);
        senders.push(tx);
        let pool = pool.clone();
        let notify_tx = notify_tx.clone();
        let stats = ingest_stats.clone();
        let loop_bytes = Arc::clone(&queued_bytes);
        let loop_shutdown = shutdown.clone();
        loops.push(tokio::spawn(
            async move {
                writer_loop(
                    &pool,
                    rx,
                    notify_tx.as_ref(),
                    &stats,
                    &loop_bytes,
                    &loop_shutdown,
                    batch_size,
                )
                .await;
                tracing::info!("writer task exiting");
            }
            .instrument(tracing::info_span!("writer", w = i)),
        ));
    }

    // Postgres: split pipeline — N insert-only workers forward per-batch
    // scratch accumulators to one aggregation task, so aggregation rows have a
    // single owner (no cross-writer contention) and insert workers scale.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    {
        // Rollups are outside the queued-byte budget, so only a few batches may wait.
        let (agg_tx, agg_rx) = tokio::sync::mpsc::channel::<Accumulators>(4);
        for i in 0..writers {
            let (tx, rx) = tokio::sync::mpsc::channel::<WriteMsg>(capacity);
            senders.push(tx);
            let pool = pool.clone();
            let stats = ingest_stats.clone();
            let loop_bytes = Arc::clone(&queued_bytes);
            let loop_shutdown = shutdown.clone();
            let agg_tx = agg_tx.clone();
            loops.push(tokio::spawn(
                async move {
                    insert_worker_loop(
                        &pool,
                        rx,
                        agg_tx,
                        &stats,
                        &loop_bytes,
                        &loop_shutdown,
                        batch_size,
                    )
                    .await;
                    tracing::info!("insert worker exiting");
                }
                .instrument(tracing::info_span!("writer", w = i)),
            ));
        }
        // Drop the template sender so the aggregation task sees channel close
        // once every worker has exited.
        drop(agg_tx);
        let pool = pool.clone();
        loops.push(tokio::spawn(
            async move {
                aggregation_loop(&pool, agg_rx, notify_tx.as_ref()).await;
                tracing::info!("aggregation task exiting");
            }
            .instrument(tracing::info_span!("aggregator")),
        ));
    }

    if writers > 1 {
        tracing::info!("spawned {writers} concurrent ingest writer tasks");
    }

    // Single supervisor handle so shutdown code awaits one join; loop panics propagate.
    let join_handle = tokio::spawn(async move {
        for handle in loops {
            if let Err(e) = handle.await {
                if let Ok(panic) = e.try_into_panic() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    });

    Ok((
        WriterHandle::new(senders, ingest_stats, queued_bytes, shutdown),
        join_handle,
    ))
}

fn count_events_in(batch: &[WriteMsg]) -> u64 {
    batch
        .iter()
        .filter(|m| matches!(m, Event(_) | EventWithAttachments(_, _)))
        .count() as u64
}

fn batch_bytes(batch: &[WriteMsg]) -> usize {
    batch.iter().map(msg_bytes).sum()
}

#[cfg(all(feature = "sqlite", not(feature = "postgres")))]
async fn writer_loop(
    pool: &DbPool,
    mut rx: tokio::sync::mpsc::Receiver<WriteMsg>,
    notify_tx: Option<&tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>>,
    ingest_stats: &IngestStats,
    queued_bytes: &AtomicUsize,
    shutdown: &tokio_util::sync::CancellationToken,
    batch_cap: usize,
) {
    use accumulator::AGGREGATION_FLUSH_INTERVAL_MS;

    let mut accumulators = Accumulators::new();
    let mut retry_pending: Vec<WriteMsg> = Vec::new();
    // Reserved byte weight of retry_pending, captured before compression so the decrement matches what send reserved (compression shrinks payloads in place).
    let mut retry_pending_bytes: usize = 0;
    let mut retry_backoff = RETRY_BACKOFF_INITIAL;
    // Set by the sentinel or a closed channel: take what is queued, then exit.
    let mut stopping = false;

    let flush_interval = std::time::Duration::from_millis(AGGREGATION_FLUSH_INTERVAL_MS as u64);
    let mut tick = tokio::time::interval(flush_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Interval fires immediately; skip that first tick.
    tick.tick().await;

    loop {
        // Retry a previously failed batch before accepting new work, backing off
        // so a brief DB outage degrades to latency instead of loss.
        if !retry_pending.is_empty() {
            let shutting_down = tokio::select! {
                biased;
                _ = shutdown.cancelled() => true,
                _ = tokio::time::sleep(retry_backoff) => false,
            };
            if flush_batch(pool, &mut retry_pending, &mut accumulators, notify_tx).await {
                queued_bytes.fetch_sub(retry_pending_bytes, Ordering::Relaxed);
                retry_pending.clear();
                retry_pending_bytes = 0;
                retry_backoff = RETRY_BACKOFF_INITIAL;
            } else if shutting_down || retry_backoff >= RETRY_BACKOFF_CAP {
                account_dropped(ingest_stats, &retry_pending);
                queued_bytes.fetch_sub(retry_pending_bytes, Ordering::Relaxed);
                retry_pending.clear();
                retry_pending_bytes = 0;
                retry_backoff = RETRY_BACKOFF_INITIAL;
            } else {
                retry_backoff = (retry_backoff * 2).min(RETRY_BACKOFF_CAP);
                continue;
            }
        }

        let first = if stopping {
            match try_recv_event(&mut rx) {
                Some(msg) => msg,
                None => {
                    flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "final").await;
                    return;
                }
            }
        } else {
            tokio::select! {
                biased;

                msg = rx.recv() => match msg {
                    Some(Shutdown) => {
                        stopping = true;
                        continue;
                    }
                    Some(msg) => msg,
                    None => {
                        flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "final").await;
                        return;
                    }
                },

                // Reliable stop: fires once the channel has drained to empty (recv is
                // biased-first, so pending data is always processed before this arm),
                // even if the Shutdown sentinel never made it into a full channel.
                _ = shutdown.cancelled() => {
                    flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "shutdown").await;
                    return;
                }

                _ = tick.tick() => {
                    flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "periodic").await;
                    continue;
                }
            }
        };

        let mut batch = Vec::with_capacity(batch_cap);
        batch.push(first);
        stopping |= fill_batch(&mut rx, &mut batch, batch_cap);

        let bytes = batch_bytes(&batch);
        if flush_batch(pool, &mut batch, &mut accumulators, notify_tx).await {
            queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
        } else if stopping {
            // No backoff ladder while stopping.
            account_dropped(ingest_stats, &batch);
            queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
        } else {
            std::mem::swap(&mut retry_pending, &mut batch);
            retry_pending_bytes = bytes;
        }
    }
}

/// Next queued event without waiting, skipping extra sentinels; `None` once the
/// channel is empty or closed.
fn try_recv_event(rx: &mut tokio::sync::mpsc::Receiver<WriteMsg>) -> Option<WriteMsg> {
    loop {
        match rx.try_recv() {
            Ok(Shutdown) => {}
            Ok(msg) => return Some(msg),
            Err(_) => return None,
        }
    }
}

/// Tops `batch` up to `batch_cap` from whatever is queued; returns whether a
/// sentinel or a closed channel was seen, so the caller switches to draining.
fn fill_batch(
    rx: &mut tokio::sync::mpsc::Receiver<WriteMsg>,
    batch: &mut Vec<WriteMsg>,
    batch_cap: usize,
) -> bool {
    let mut stop = false;
    while batch.len() < batch_cap {
        match rx.try_recv() {
            Ok(Shutdown) => stop = true,
            Ok(msg) => batch.push(msg),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return true,
        }
    }
    stop
}

/// Forward a batch scratch to the aggregation task (awaits if it's behind,
/// which backpressures this worker naturally).
#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
async fn forward_scratch(agg_tx: &tokio::sync::mpsc::Sender<Accumulators>, scratch: Accumulators) {
    if scratch.is_empty() {
        return;
    }
    if agg_tx.send(scratch).await.is_err() {
        tracing::error!("aggregation task gone; dropping aggregate deltas");
    }
}

/// Insert-only worker for the Postgres split pipeline: drains its queue in
/// batches, runs the bulk-insert transaction, and forwards the resulting
/// scratch accumulators to the aggregation task.
#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
async fn insert_worker_loop(
    pool: &DbPool,
    mut rx: tokio::sync::mpsc::Receiver<WriteMsg>,
    agg_tx: tokio::sync::mpsc::Sender<Accumulators>,
    ingest_stats: &IngestStats,
    queued_bytes: &AtomicUsize,
    shutdown: &tokio_util::sync::CancellationToken,
    batch_cap: usize,
) {
    use flush::flush_batch_insert_only;

    let mut retry_pending: Vec<WriteMsg> = Vec::new();
    let mut retry_pending_bytes: usize = 0;
    let mut retry_backoff = RETRY_BACKOFF_INITIAL;
    // Set by this worker's sentinel or a closed channel: take what is queued, then exit.
    let mut stopping = false;

    loop {
        // Retry a previously failed batch before accepting new work, backing off
        // so a brief DB outage degrades to latency instead of loss.
        if !retry_pending.is_empty() {
            let shutting_down = tokio::select! {
                biased;
                _ = shutdown.cancelled() => true,
                _ = tokio::time::sleep(retry_backoff) => false,
            };
            match flush_batch_insert_only(pool, &mut retry_pending).await {
                Some(scratch) => {
                    queued_bytes.fetch_sub(retry_pending_bytes, Ordering::Relaxed);
                    retry_pending.clear();
                    retry_pending_bytes = 0;
                    retry_backoff = RETRY_BACKOFF_INITIAL;
                    forward_scratch(&agg_tx, scratch).await;
                }
                None if shutting_down || retry_backoff >= RETRY_BACKOFF_CAP => {
                    account_dropped(ingest_stats, &retry_pending);
                    queued_bytes.fetch_sub(retry_pending_bytes, Ordering::Relaxed);
                    retry_pending.clear();
                    retry_pending_bytes = 0;
                    retry_backoff = RETRY_BACKOFF_INITIAL;
                }
                None => {
                    retry_backoff = (retry_backoff * 2).min(RETRY_BACKOFF_CAP);
                    continue;
                }
            }
        }

        let first = if stopping {
            match try_recv_event(&mut rx) {
                Some(msg) => msg,
                None => return,
            }
        } else {
            tokio::select! {
                biased;

                msg = rx.recv() => match msg {
                    Some(Shutdown) => {
                        stopping = true;
                        continue;
                    }
                    Some(msg) => msg,
                    None => return,
                },

                // Reliable stop, independent of the (possibly full) data channel.
                // Biased recv drains pending work first; this arm fires only once empty.
                _ = shutdown.cancelled() => return,
            }
        };

        let mut batch = Vec::with_capacity(batch_cap);
        batch.push(first);
        stopping |= fill_batch(&mut rx, &mut batch, batch_cap);

        let bytes = batch_bytes(&batch);
        match flush_batch_insert_only(pool, &mut batch).await {
            Some(scratch) => {
                queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
                forward_scratch(&agg_tx, scratch).await;
            }
            None if stopping => {
                // No backoff ladder while stopping.
                account_dropped(ingest_stats, &batch);
                queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
            }
            None => {
                std::mem::swap(&mut retry_pending, &mut batch);
                retry_pending_bytes = bytes;
            }
        }
    }
}

/// Sole owner of aggregation state and SQL in the Postgres split pipeline:
/// merges scratch deltas from insert workers, flushes on the timer or size
/// thresholds, and exits (after a final flush) when every worker is gone.
#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
async fn aggregation_loop(
    pool: &DbPool,
    mut rx: tokio::sync::mpsc::Receiver<Accumulators>,
    notify_tx: Option<&tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>>,
) {
    use accumulator::AGGREGATION_FLUSH_INTERVAL_MS;

    let mut accumulators = Accumulators::new();
    let flush_interval = std::time::Duration::from_millis(AGGREGATION_FLUSH_INTERVAL_MS as u64);
    let mut tick = tokio::time::interval(flush_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Interval fires immediately; skip that first tick.
    tick.tick().await;

    loop {
        tokio::select! {
            biased;

            scratch = rx.recv() => match scratch {
                Some(scratch) => {
                    accumulators.merge(&scratch);
                    if accumulators.should_flush() {
                        if let Err(e) = flush_aggregation(pool, &mut accumulators, notify_tx).await {
                            tracing::error!("aggregation flush failed: {e}");
                        }
                    }
                }
                None => {
                    flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "final").await;
                    return;
                }
            },

            _ = tick.tick() => {
                flush_remaining_aggregation(pool, &mut accumulators, notify_tx, "periodic").await;
            }
        }
    }
}

/// Flush whatever the accumulators still hold on the way out of a loop;
/// `label` names the exit so the log says which path lost the delta.
async fn flush_remaining_aggregation(
    pool: &DbPool,
    accumulators: &mut Accumulators,
    notify_tx: Option<&tokio::sync::mpsc::Sender<crate::notify::NotificationEvent>>,
    label: &str,
) {
    if accumulators.is_empty() {
        return;
    }
    if let Err(e) = flush_aggregation(pool, accumulators, notify_tx).await {
        tracing::error!("{label} aggregation flush failed: {e}");
    }
}

/// A batch that will never be retried: log it and count it as dropped.
fn account_dropped(ingest_stats: &IngestStats, batch: &[WriteMsg]) {
    let dropped = count_events_in(batch);
    tracing::error!("dropping {dropped} events after repeated flush failures");
    ingest_stats
        .events_dropped
        .fetch_add(dropped, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::ingest::models::{StorableAttachment, StorableEvent};
    use accumulator::Accumulators;
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    use flush::flush_batch;
    use flush::{flush_aggregation, insert_event};
    use simple_hll::HyperLogLog;

    type LogRow = (Vec<u8>, Option<String>, Option<String>, Option<String>);

    async fn test_pool() -> DbPool {
        db::open_test_pool().await
    }

    fn test_stats() -> Arc<IngestStats> {
        Arc::new(IngestStats::new())
    }

    fn make_event(event_id: &str) -> StorableEvent {
        StorableEvent::test_default(event_id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_and_send_event() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        handle.send_event(make_event("w1")).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let event = db::get_event(&pool, "w1").await.unwrap();
        assert!(event.is_some());
        assert_eq!(event.unwrap().title.as_deref(), Some("test"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_and_send_event_with_attachment() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        let att = StorableAttachment {
            event_id: "w2".to_string(),
            filename: "log.txt".to_string(),
            content_type: Some("text/plain".to_string()),
            data: b"log contents".to_vec(),
        };

        handle
            .send_event_with_attachments(make_event("w2"), vec![att])
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert!(db::get_event(&pool, "w2").await.unwrap().is_some());

        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM attachments WHERE event_id = 'w2'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 1);
    }

    async fn flush_msgs(pool: &DbPool, mut batch: Vec<WriteMsg>) {
        #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
        assert!(flush_batch(pool, &mut batch, &mut Accumulators::new(), None).await);
        #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
        assert!(flush::flush_batch_insert_only(pool, &mut batch)
            .await
            .is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nan_metric_does_not_fail_the_batch() {
        let pool = test_pool().await;
        let mut metric = make_event("m1");
        metric.item_type = crate::ingest::models::ItemType::Metric;
        metric.payload = b"x:nan|c\ny:2|c".to_vec();
        let mut other = make_event("e1");
        other.project_id = 2;
        flush_msgs(&pool, vec![WriteMsg::Event(metric), WriteMsg::Event(other)]).await;

        assert!(db::get_event(&pool, "e1").await.unwrap().is_some());
        let rows: Vec<(String, f64)> = sqlx::query_as("SELECT mri, value FROM metrics")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, vec![("counter:custom/y@none".to_string(), 2.0)]);
    }

    fn event_with_attachment(
        event_id: &str,
        project_id: u64,
        filename: &str,
        data: &[u8],
    ) -> WriteMsg {
        let mut event = make_event(event_id);
        event.project_id = project_id;
        let att = StorableAttachment {
            event_id: event_id.to_string(),
            filename: filename.to_string(),
            content_type: Some("text/plain".to_string()),
            data: data.to_vec(),
        };
        WriteMsg::EventWithAttachments(event, vec![att])
    }

    async fn attachment_rows(pool: &DbPool, event_id: &str) -> Vec<(String, Vec<u8>)> {
        sqlx::query_as(db::sql!(
            "SELECT filename, data FROM attachments WHERE event_id = ?1 ORDER BY filename"
        ))
        .bind(event_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attachment_on_another_projects_event_is_dropped() {
        let pool = test_pool().await;
        flush_msgs(
            &pool,
            vec![event_with_attachment("xp-1", 1, "log.txt", b"owner")],
        )
        .await;

        let mut foreign = event_with_attachment("xp-1", 2, "log.txt", b"attacker");
        if let WriteMsg::EventWithAttachments(_, atts) = &mut foreign {
            atts.push(StorableAttachment {
                event_id: "xp-1".to_string(),
                filename: "extra.txt".to_string(),
                content_type: None,
                data: b"attacker".to_vec(),
            });
        }
        flush_msgs(&pool, vec![foreign]).await;

        assert_eq!(
            attachment_rows(&pool, "xp-1").await,
            vec![("log.txt".to_string(), b"owner".to_vec())]
        );
        let owner: (i64,) = sqlx::query_as("SELECT project_id FROM events WHERE event_id = 'xp-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner.0, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owning_project_attachment_lands_on_new_and_resent_event() {
        let pool = test_pool().await;
        flush_msgs(
            &pool,
            vec![event_with_attachment("own-1", 1, "log.txt", b"first")],
        )
        .await;
        assert_eq!(
            attachment_rows(&pool, "own-1").await,
            vec![("log.txt".to_string(), b"first".to_vec())]
        );

        flush_msgs(
            &pool,
            vec![event_with_attachment("own-1", 1, "log.txt", b"second")],
        )
        .await;
        assert_eq!(
            attachment_rows(&pool, "own-1").await,
            vec![("log.txt".to_string(), b"second".to_vec())]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_bytes_returns_to_zero_after_flush() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        for i in 0..5 {
            let mut e = make_event(&format!("qb{i}"));
            e.payload = vec![0u8; 1024];
            handle.send_event(e).unwrap();
        }
        assert!(handle.queued_bytes() > 0, "sends must reserve bytes");

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            handle.queued_bytes(),
            0,
            "flushed messages must release every reserved byte"
        );

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_flushing_multiple_events() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        for i in 0..10 {
            handle.send_event(make_event(&format!("batch{i}"))).unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 10);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_without_events() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn insert_event_with_fingerprint_creates_issue() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        let mut event = make_event("fp1");
        event.fingerprint = Some("abcdef0123456789".to_string());

        handle.send_event(event).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'abcdef0123456789'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplicate_event_does_not_increment_issue_count() {
        let pool = test_pool().await;

        let mut event = make_event("dup1");
        event.fingerprint = Some("aaaa000000000000".to_string());

        let mut acc = Accumulators::new();

        if insert_event(&pool, &event).await.unwrap() {
            acc.accumulate(&event);
        }
        if insert_event(&pool, &event).await.unwrap() {
            acc.accumulate(&event);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'aaaa000000000000'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);
    }

    /// A batch that re-sends an already-inserted event_id (SDK envelope retry) must raise the issue event_count only for genuinely new rows; the duplicate is dropped by ON CONFLICT DO NOTHING and must not be accumulated.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retried_event_id_not_double_counted_in_batch() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        // First flush: insert one event for the fingerprint.
        let mut e1 = make_event("dedup1");
        e1.fingerprint = Some("dedup_fp".to_string());
        let mut batch1 = vec![WriteMsg::Event(e1)];
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);
        assert!(flush_batch(&pool, &mut batch1, &mut acc, None).await);

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'dedup_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);

        // Second flush: the same event_id (a retry, silently dropped) plus one genuinely new event_id on the same fingerprint; event_count must rise by exactly 1, not 2.
        let mut dup = make_event("dedup1");
        dup.fingerprint = Some("dedup_fp".to_string());
        let mut fresh = make_event("dedup2");
        fresh.fingerprint = Some("dedup_fp".to_string());
        let mut batch2 = vec![WriteMsg::Event(dup), WriteMsg::Event(fresh)];
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);
        assert!(flush_batch(&pool, &mut batch2, &mut acc, None).await);

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'dedup_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 2, "retried event_id must not inflate issue count");
    }

    /// Inserts one batch and runs the aggregation flush for it on either backend.
    async fn flush_and_aggregate(pool: &DbPool, mut batch: Vec<WriteMsg>) {
        #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
        {
            let mut acc = Accumulators::new();
            acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);
            assert!(flush_batch(pool, &mut batch, &mut acc, None).await);
        }
        #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
        {
            let mut scratch = flush::flush_batch_insert_only(pool, &mut batch)
                .await
                .expect("insert-only flush must succeed");
            flush_aggregation(pool, &mut scratch, None).await.unwrap();
        }
    }

    async fn issue_counts(pool: &DbPool, fingerprint: &str) -> Vec<(i64, i64)> {
        sqlx::query_as(db::sql!(
            "SELECT project_id, event_count FROM issues WHERE fingerprint = ?1 ORDER BY project_id"
        ))
        .bind(fingerprint)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplicate_event_id_in_one_batch_counts_once() {
        let pool = test_pool().await;
        let batch = (0..3)
            .map(|_| {
                let mut e = make_event("dupbatch1");
                e.fingerprint = Some("dupbatch_fp".to_string());
                e.tags = vec![("browser".to_string(), "chrome".to_string())];
                WriteMsg::Event(e)
            })
            .collect();
        flush_and_aggregate(&pool, batch).await;

        let rows: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM events WHERE event_id = 'dupbatch1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows.0, 1);
        assert_eq!(issue_counts(&pool, "dupbatch_fp").await, vec![(1, 1)]);
        assert_eq!(
            tag_rows(&pool, "dupbatch_fp", "browser").await,
            vec![("chrome".to_string(), 1)]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_event_id_from_two_projects_counts_for_the_stored_one() {
        let pool = test_pool().await;
        let batch = [2, 1]
            .into_iter()
            .map(|project_id| {
                let mut e = make_event("xpbatch1");
                e.project_id = project_id;
                e.fingerprint = Some("xpbatch_fp".to_string());
                WriteMsg::Event(e)
            })
            .collect();
        flush_and_aggregate(&pool, batch).await;

        let stored: Vec<(i64,)> =
            sqlx::query_as("SELECT project_id FROM events WHERE event_id = 'xpbatch1'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            stored,
            vec![(2,)],
            "the first message in the batch is stored"
        );
        assert_eq!(issue_counts(&pool, "xpbatch_fp").await, vec![(2, 1)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn span_with_the_same_id_does_not_swallow_the_event() {
        for span_first in [true, false] {
            let pool = test_pool().await;
            let mut event = make_event("spanev1");
            event.fingerprint = Some("spanev_fp".to_string());
            let mut span = make_event("spanev1");
            span.item_type = crate::ingest::models::ItemType::Span;
            span.release = Some("span@1.0".to_string());
            let (event, span) = (WriteMsg::Event(event), WriteMsg::Event(span));
            let batch = if span_first {
                vec![span, event]
            } else {
                vec![event, span]
            };
            flush_and_aggregate(&pool, batch).await;

            assert_eq!(
                issue_counts(&pool, "spanev_fp").await,
                vec![(1, 1)],
                "span_first={span_first}"
            );
            // A span sharing a newly inserted event's id is accumulated, whatever its position.
            let releases: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM releases WHERE project_id = 1 AND version = 'span@1.0'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(releases.0, 1, "span_first={span_first}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_events_same_fingerprint_increments_count() {
        let pool = test_pool().await;

        let mut event1 = make_event("e1");
        event1.fingerprint = Some("bbbb000000000000".to_string());
        event1.timestamp = 100;

        let mut event2 = make_event("e2");
        event2.fingerprint = Some("bbbb000000000000".to_string());
        event2.timestamp = 200;

        let mut acc = Accumulators::new();
        if insert_event(&pool, &event1).await.unwrap() {
            acc.accumulate(&event1);
        }
        if insert_event(&pool, &event2).await.unwrap() {
            acc.accumulate(&event2);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        use sqlx::Row;
        let row = sqlx::query(
            "SELECT event_count, first_seen, last_seen FROM issues WHERE fingerprint = 'bbbb000000000000'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let count: i64 = row.get("event_count");
        let first_seen: i64 = row.get("first_seen");
        let last_seen: i64 = row.get("last_seen");
        assert_eq!(count, 2);
        assert_eq!(first_seen, 100);
        assert_eq!(last_seen, 200);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolved_issue_reopens_on_new_event() {
        let pool = test_pool().await;

        let mut event1 = make_event("r1");
        event1.fingerprint = Some("cccc000000000000".to_string());
        let mut acc = Accumulators::new();
        if insert_event(&pool, &event1).await.unwrap() {
            acc.accumulate(&event1);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        sqlx::query("UPDATE issues SET status = 'resolved' WHERE fingerprint = 'cccc000000000000'")
            .execute(&pool)
            .await
            .unwrap();

        let mut event2 = make_event("r2");
        event2.fingerprint = Some("cccc000000000000".to_string());
        let mut acc2 = Accumulators::new();
        if insert_event(&pool, &event2).await.unwrap() {
            acc2.accumulate(&event2);
        }
        flush_aggregation(&pool, &mut acc2, None).await.unwrap();

        let row: (String,) =
            sqlx::query_as("SELECT status FROM issues WHERE fingerprint = 'cccc000000000000'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, "unresolved");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_flush_batches_tags() {
        let pool = test_pool().await;

        let mut event1 = make_event("t1");
        event1.fingerprint = Some("tttt000000000000".to_string());
        event1.tags = vec![("browser".to_string(), "chrome".to_string())];

        let mut event2 = make_event("t2");
        event2.fingerprint = Some("tttt000000000000".to_string());
        event2.tags = vec![
            ("browser".to_string(), "chrome".to_string()),
            ("os".to_string(), "linux".to_string()),
        ];

        let mut acc = Accumulators::new();
        if insert_event(&pool, &event1).await.unwrap() {
            acc.accumulate(&event1);
        }
        if insert_event(&pool, &event2).await.unwrap() {
            acc.accumulate(&event2);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let row: (i64,) = sqlx::query_as(
            "SELECT count FROM issue_tag_values WHERE fingerprint = 'tttt000000000000' AND tag_key = 'browser' AND tag_value = 'chrome'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 2);

        let row: (i64,) = sqlx::query_as(
            "SELECT count FROM issue_tag_values WHERE fingerprint = 'tttt000000000000' AND tag_key = 'os' AND tag_value = 'linux'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1);
    }

    async fn tag_rows(pool: &DbPool, fingerprint: &str, key: &str) -> Vec<(String, i64)> {
        sqlx::query_as(crate::db::sql!(
            "SELECT tag_value, count FROM issue_tag_values
             WHERE fingerprint = ?1 AND tag_key = ?2 ORDER BY tag_value"
        ))
        .bind(fingerprint)
        .bind(key)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn event_with_env_release(event_id: &str, fingerprint: &str) -> StorableEvent {
        let mut event = make_event(event_id);
        event.fingerprint = Some(fingerprint.to_string());
        event.environment = Some("prod".to_string());
        event.release = Some("app@1.0".to_string());
        event
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn environment_and_release_tags_land_ahead_of_a_full_tag_set() {
        let pool = test_pool().await;
        let mut event = event_with_env_release("cap1", "capfp");
        event.tags = (0..crate::ingest::models::MAX_TAGS_PER_EVENT)
            .map(|i| (format!("k{i:03}"), "v".to_string()))
            .collect();

        let mut acc = Accumulators::new();
        assert!(insert_event(&pool, &event).await.unwrap());
        acc.accumulate(&event);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        assert_eq!(
            tag_rows(&pool, "capfp", "environment").await,
            vec![("prod".to_string(), 1)]
        );
        assert_eq!(
            tag_rows(&pool, "capfp", "release").await,
            vec![("app@1.0".to_string(), 1)]
        );
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_tag_values WHERE fingerprint = 'capfp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, crate::ingest::models::MAX_TAGS_PER_EVENT as i64);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sdk_environment_tag_is_replaced_by_the_column_on_both_write_paths() {
        let pool = test_pool().await;
        let mut batched = event_with_env_release("sdk1", "sdkfp");
        batched.tags = vec![("environment".to_string(), "sdk-env".to_string())];
        let mut acc = Accumulators::new();
        assert!(insert_event(&pool, &batched).await.unwrap());
        acc.accumulate(&batched);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let mut synced = event_with_env_release("sdk2", "sdkfp");
        synced.tags = batched.tags.clone();
        assert!(insert_event(&pool, &synced).await.unwrap());
        let mut tx = crate::db::begin_write(&pool).await.unwrap();
        crate::queries::event_writes::upsert_issue_from_event(&mut tx, &synced)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            tag_rows(&pool, "sdkfp", "environment").await,
            vec![("prod".to_string(), 2)]
        );
        assert_eq!(
            tag_rows(&pool, "sdkfp", "release").await,
            vec![("app@1.0".to_string(), 2)]
        );
    }

    /// Regression test for the accumulate-then-clear race: when `should_agg=true`,
    /// events in the current batch must be accumulated *before* the aggregation
    /// flush runs, so every fingerprint gets a matching issue row.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_batch_with_agg_creates_issue_for_all_events() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        // Batch 1: insert events, accumulate only (should_agg=false because <1s)
        let mut e1 = make_event("race1");
        e1.fingerprint = Some("race_fp_1".to_string());
        let mut batch1 = vec![WriteMsg::Event(e1)];
        assert!(flush_batch(&pool, &mut batch1, &mut acc, None).await);
        // Issue should NOT exist yet -- accumulators hold the delta in memory
        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'race_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0, "issue should not be flushed yet");

        // Force the next flush_batch to trigger aggregation
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        // Batch 2: new fingerprint -- this batch triggers should_agg=true.
        // The bug was that batch-2 events were accumulated *after* the
        // aggregation flush, leaving them orphaned with no issue row.
        let mut e2 = make_event("race2");
        e2.fingerprint = Some("race_fp_2".to_string());
        let mut batch2 = vec![WriteMsg::Event(e2)];
        assert!(flush_batch(&pool, &mut batch2, &mut acc, None).await);

        // Both fingerprints should now have matching issue rows
        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'race_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "batch-1 fingerprint must have an issue row");

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'race_fp_2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "batch-2 fingerprint must have an issue row");
    }

    /// A transient flush failure must not drop the batch: the writer holds it
    /// across the backoff ladder and lands it once the DB recovers. Failure is
    /// injected via `query_only` on the single-connection SQLite writer pool.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_flush_failure_recovers_without_loss() {
        let pool = test_pool().await;
        let stats = test_stats();
        let (handle, _join) = spawn(pool.clone(), None, stats.clone(), 1, BATCH_SIZE)
            .await
            .unwrap();

        sqlx::query("PRAGMA query_only = ON")
            .execute(&pool)
            .await
            .unwrap();
        handle.send_event(make_event("recover1")).unwrap();

        // Initial flush and the first backed-off retry both fail read-only.
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(db::get_event(&pool, "recover1").await.unwrap().is_none());
        assert_eq!(
            stats.events_dropped.load(Ordering::Relaxed),
            0,
            "failed batch must be held, not dropped"
        );

        sqlx::query("PRAGMA query_only = OFF")
            .execute(&pool)
            .await
            .unwrap();
        // Next rung of the backoff ladder (<=1s away) must land the batch.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        assert!(db::get_event(&pool, "recover1").await.unwrap().is_some());
        assert_eq!(stats.events_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(
            handle.queued_bytes(),
            0,
            "recovered batch must release its reserved bytes"
        );

        let _ = handle.shutdown();
    }

    /// The retry backoff sleep must stay responsive to shutdown: cancellation
    /// interrupts the sleep and the writer exits promptly.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_backoff_stays_responsive_to_shutdown() {
        let pool = test_pool().await;
        let (handle, join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        sqlx::query("PRAGMA query_only = ON")
            .execute(&pool)
            .await
            .unwrap();
        handle.send_event(make_event("stall1")).unwrap();

        // Land inside a backoff sleep (500ms rung done, 1s rung in progress).
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let _ = handle.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(2), join)
            .await
            .expect("writer must exit promptly while backing off")
            .unwrap();
    }

    /// A flush that fails on both the attempt and its retry must not fold the batch into the accumulators (merge-on-commit); injected via a closed pool.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_flush_does_not_accumulate() {
        let pool = test_pool().await;
        pool.close().await;

        let mut acc = Accumulators::new();
        let mut e = make_event("failx");
        e.fingerprint = Some("fail_x_fp".to_string());
        let mut batch = vec![WriteMsg::Event(e)];

        assert!(
            !flush_batch(&pool, &mut batch, &mut acc, None).await,
            "flush against a closed pool must fail"
        );
        assert!(
            acc.issues.is_empty(),
            "a failed flush must not accumulate its batch"
        );
    }

    /// Regression for the accumulator-lifecycle bug: a prior non-flushed delta (committed batch, still in memory) must survive a later batch whose aggregation flush fails twice, and the failed batch must not pollute the accumulators (old code cleared the maps in the double-failure branch).
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_agg_flush_preserves_prior_deltas() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        // Batch 1: non-agg path commits its rows and merges into the accumulators (the issue delta is in memory, not yet in the DB).
        let mut e1 = make_event("prior1");
        e1.fingerprint = Some("prior_fp".to_string());
        e1.release = Some("prior@1.0".to_string());
        let mut batch1 = vec![WriteMsg::Event(e1)];
        assert!(flush_batch(&pool, &mut batch1, &mut acc, None).await);
        assert_eq!(
            acc.issues
                .get(&(1, "prior_fp".to_string()))
                .map(|d| d.event_count),
            Some(1),
            "prior batch must be held in the accumulators"
        );

        // Force the aggregation path for the next batch, then close the pool so both the attempt and its retry fail.
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);
        pool.close().await;

        let mut e2 = make_event("fail1");
        e2.fingerprint = Some("fail_fp".to_string());
        e2.release = Some("fail@1.0".to_string());
        let mut batch2 = vec![WriteMsg::Event(e2)];
        assert!(
            !flush_batch(&pool, &mut batch2, &mut acc, None).await,
            "aggregation flush against a closed pool must fail"
        );

        assert_eq!(
            acc.issues
                .get(&(1, "prior_fp".to_string()))
                .map(|d| d.event_count),
            Some(1),
            "prior committed delta must survive a double failure"
        );
        assert!(
            !acc.issues.contains_key(&(1, "fail_fp".to_string())),
            "the failed batch must not be merged into the accumulators"
        );
        assert!(
            acc.releases.contains_key(&(1, "prior@1.0".to_string())),
            "prior release delta must survive the rollback"
        );
        assert!(
            !acc.releases.contains_key(&(1, "fail@1.0".to_string())),
            "the failed batch's release must not be merged"
        );
    }

    fn give_up_backdated() -> Option<std::time::Instant> {
        Some(std::time::Instant::now() - accumulator::AGG_FLUSH_GIVE_UP)
    }

    /// A failing delta is kept inside the window, dropped after it, and a later one flushes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_agg_flush_keeps_delta_then_gives_up() {
        let live = test_pool().await;
        let closed = test_pool().await;
        closed.close().await;

        let mut acc = Accumulators::new();
        let mut e1 = make_event("giveup1");
        e1.fingerprint = Some("giveup_fp".to_string());
        assert!(insert_event(&live, &e1).await.unwrap());
        acc.accumulate(&e1);

        let err = flush_aggregation(&closed, &mut acc, None)
            .await
            .expect_err("flush against a closed pool must fail");
        assert!(
            matches!(
                err.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::PoolClosed)
            ),
            "unexpected error: {err:#}"
        );
        let since = acc.failing_since.expect("first failure opens the window");
        assert!(acc.issues.contains_key(&(1, "giveup_fp".to_string())));

        assert!(flush_aggregation(&closed, &mut acc, None).await.is_err());
        assert_eq!(acc.failing_since, Some(since), "window start is kept");
        assert!(!acc.is_empty(), "delta is kept inside the window");

        acc.failing_since = give_up_backdated();
        assert!(flush_aggregation(&closed, &mut acc, None).await.is_err());
        assert!(acc.is_empty(), "delta is dropped after the window");
        assert!(acc.failing_since.is_none());

        let mut e2 = make_event("giveup2");
        e2.fingerprint = Some("giveup_fp".to_string());
        assert!(insert_event(&live, &e2).await.unwrap());
        acc.accumulate(&e2);
        assert!(flush_aggregation(&closed, &mut acc, None).await.is_err());
        assert!(!acc.is_empty(), "a fresh failure must not drop immediately");
        assert!(acc.failing_since.is_some_and(|s| s > since));

        flush_aggregation(&live, &mut acc, None).await.unwrap();
        assert!(acc.is_empty());
        assert!(acc.failing_since.is_none());
        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'giveup_fp'")
                .fetch_one(&live)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "only the delta after the drop lands");
    }

    /// A batch whose aggregation keeps failing commits its events insert-only and drops the delta after the window.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_batch_commits_events_when_aggregation_fails() {
        let pool = test_pool().await;
        sqlx::query("DROP TABLE issue_tag_values")
            .execute(&pool)
            .await
            .unwrap();

        let mut acc = Accumulators::new();
        let mut prior = make_event("window1");
        prior.fingerprint = Some("window_fp".to_string());
        prior.tags = vec![("browser".to_string(), "chrome".to_string())];
        acc.accumulate(&prior);
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        let mut e = make_event("window2");
        e.fingerprint = Some("batch_fp".to_string());
        let mut batch = vec![WriteMsg::Event(e)];

        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);
        assert!(db::get_event(&pool, "window2").await.unwrap().is_some());
        assert!(
            acc.failing_since.is_some(),
            "aggregation failure opens the window"
        );
        assert!(acc.issues.contains_key(&(1, "window_fp".to_string())));
        assert_eq!(
            acc.issues
                .get(&(1, "batch_fp".to_string()))
                .map(|d| d.event_count),
            Some(1),
            "the insert-only commit merges its scratch once"
        );

        // No fingerprint, so this batch's scratch is empty.
        let mut batch2 = vec![WriteMsg::Event(make_event("window3"))];
        acc.failing_since = give_up_backdated();
        assert!(flush_batch(&pool, &mut batch2, &mut acc, None).await);
        assert!(db::get_event(&pool, "window3").await.unwrap().is_some());
        assert!(acc.is_empty(), "delta is dropped after the window");
        assert!(acc.failing_since.is_none());
    }

    /// A batch whose insert fails never ran aggregation, so it must not age or drop the prior delta.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_batch_insert_keeps_the_prior_delta() {
        let pool = test_pool().await;
        pool.close().await;

        let mut acc = Accumulators::new();
        let mut prior = make_event("keep1");
        prior.fingerprint = Some("keep_fp".to_string());
        acc.accumulate(&prior);
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        let mut batch = vec![WriteMsg::Event(make_event("keep2"))];
        for _ in 0..2 {
            assert!(!flush_batch(&pool, &mut batch, &mut acc, None).await);
            assert!(acc.issues.contains_key(&(1, "keep_fp".to_string())));
            assert!(acc.failing_since.is_none(), "no aggregation ran");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_flush_merges_hll() {
        let pool = test_pool().await;

        let mut event1 = make_event("h1");
        event1.fingerprint = Some("hhhh000000000000".to_string());
        event1.user_identifier = Some("user-a".to_string());

        let mut event2 = make_event("h2");
        event2.fingerprint = Some("hhhh000000000000".to_string());
        event2.user_identifier = Some("user-b".to_string());

        let mut acc = Accumulators::new();
        if insert_event(&pool, &event1).await.unwrap() {
            acc.accumulate(&event1);
        }
        if insert_event(&pool, &event2).await.unwrap() {
            acc.accumulate(&event2);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        use sqlx::Row;
        let row = sqlx::query("SELECT user_hll FROM issues WHERE fingerprint = 'hhhh000000000000'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let hll_blob: Vec<u8> = row.get("user_hll");
        let hll: HyperLogLog<12> = HyperLogLog::with_registers(hll_blob);
        assert_eq!(hll.count() as u64, 2);
    }

    /// The periodic timer should flush accumulated issue deltas to the DB
    /// even when no new events arrive -- without needing a shutdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_flushes_issues_without_new_events() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        let mut event = make_event("timer1");
        event.fingerprint = Some("timer_fp_1".to_string());
        handle.send_event(event).unwrap();

        // The first batch flush inserts the event and accumulates the delta
        // but won't aggregate yet (should_flush = false, <1s elapsed).
        // Wait for the event to be processed, then check no issue row yet.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'timer_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0, "issue should not exist before timer fires");

        // Wait for the periodic timer to fire (~1s interval + margin)
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'timer_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "periodic timer should have flushed the issue");

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// Multiple fingerprints accumulated in a single batch should all get
    /// flushed together when the periodic timer fires.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_flushes_multiple_fingerprints() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        for i in 0..5 {
            let mut e = make_event(&format!("multi{i}"));
            e.fingerprint = Some(format!("multi_fp_{i}"));
            handle.send_event(e).unwrap();
        }

        // Let events process, then wait for timer
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint LIKE 'multi_fp_%'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 5, "all 5 fingerprints should have issue rows");

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// Same fingerprint across two timer cycles: event_count should
    /// correctly increment, not reset or double-count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_same_fingerprint_across_cycles() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        let mut e1 = make_event("cross1");
        e1.fingerprint = Some("cross_fp".to_string());
        e1.timestamp = 100;
        handle.send_event(e1).unwrap();

        // Wait for cycle 1 to flush
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'cross_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "should be 1 after first cycle");

        // Send second event with same fingerprint
        let mut e2 = make_event("cross2");
        e2.fingerprint = Some("cross_fp".to_string());
        e2.timestamp = 200;
        handle.send_event(e2).unwrap();

        // Wait for cycle 2 to flush
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        use sqlx::Row;
        let row = sqlx::query(
            "SELECT event_count, first_seen, last_seen FROM issues WHERE fingerprint = 'cross_fp'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row.get::<i64, _>("event_count"),
            2,
            "should be 2 after second cycle"
        );
        assert_eq!(row.get::<i64, _>("first_seen"), 100);
        assert_eq!(row.get::<i64, _>("last_seen"), 200);

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// Tags and HLL data should be flushed by the periodic timer,
    /// not just issue rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_flushes_tags_and_hll() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        let mut e1 = make_event("th1");
        e1.fingerprint = Some("th_fp".to_string());
        e1.tags = vec![("browser".to_string(), "firefox".to_string())];
        e1.user_identifier = Some("user-x".to_string());
        handle.send_event(e1).unwrap();

        let mut e2 = make_event("th2");
        e2.fingerprint = Some("th_fp".to_string());
        e2.tags = vec![("browser".to_string(), "firefox".to_string())];
        e2.user_identifier = Some("user-y".to_string());
        handle.send_event(e2).unwrap();

        // Wait for periodic flush
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        // Tag count should be 2
        let row: (i64,) = sqlx::query_as(
            "SELECT count FROM issue_tag_values WHERE fingerprint = 'th_fp' AND tag_key = 'browser' AND tag_value = 'firefox'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 2, "tag count should be flushed by timer");

        // HLL should reflect 2 distinct users
        use sqlx::Row;
        let row = sqlx::query("SELECT user_hll FROM issues WHERE fingerprint = 'th_fp'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let hll_blob: Vec<u8> = row.get("user_hll");
        let hll: HyperLogLog<12> = HyperLogLog::with_registers(hll_blob);
        assert_eq!(hll.count() as u64, 2, "HLL should reflect 2 users");

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// After a periodic flush, new events for fresh fingerprints should
    /// accumulate and flush correctly on the next cycle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_handles_subsequent_events() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        // First event, wait for periodic flush
        let mut e1 = make_event("seq1");
        e1.fingerprint = Some("seq_fp_1".to_string());
        handle.send_event(e1).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'seq_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "first fingerprint should be flushed");

        // Second event with a different fingerprint, after the first cycle
        let mut e2 = make_event("seq2");
        e2.fingerprint = Some("seq_fp_2".to_string());
        handle.send_event(e2).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'seq_fp_2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            row.0, 1,
            "second fingerprint should be flushed by next cycle"
        );

        // First fingerprint count should still be 1 (not double-counted)
        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'seq_fp_1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "first fingerprint event_count must not double");

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// The periodic timer should be a no-op when there's nothing accumulated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_noop_when_empty() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        // Let a few timer ticks pass with no events sent
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;

        // No issues should exist
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM issues")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 0, "no issues should exist when no events were sent");

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// Events arriving right as the timer would fire should not lose data.
    /// The biased select prioritizes rx.recv(), so events get batched first;
    /// accumulated deltas from the batch flush via the next timer tick.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_timer_events_near_tick_boundary() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 1, BATCH_SIZE)
            .await
            .unwrap();

        // Send first event right away
        let mut e1 = make_event("boundary1");
        e1.fingerprint = Some("boundary_fp".to_string());
        handle.send_event(e1).unwrap();

        // Wait ~900ms (just under the 1s timer interval) then send another
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let mut e2 = make_event("boundary2");
        e2.fingerprint = Some("boundary_fp".to_string());
        handle.send_event(e2).unwrap();

        // Wait for timer to fire and flush
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'boundary_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            row.0, 2,
            "both events must be counted even near tick boundary"
        );

        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // --- session aggregates ---

    use crate::ingest::models::{ItemType, SessionBucket};

    fn make_session_event(
        event_id: &str,
        release: &str,
        buckets: Vec<SessionBucket>,
    ) -> StorableEvent {
        let mut e = StorableEvent::new(
            event_id.to_string(),
            ItemType::Session,
            vec![0],
            1,
            "k".to_string(),
        );
        e.timestamp = 1000;
        e.release = Some(release.to_string());
        e.session_buckets = buckets;
        e
    }

    fn bucket(crashed: u64, errored: u64, did: Option<&str>) -> SessionBucket {
        SessionBucket {
            release: "app@1.0".to_string(),
            environment: "prod".to_string(),
            started_ts: 1000,
            total: 1,
            crashed,
            errored,
            errored_sid: None,
            abnormal: 0,
            did: did.map(String::from),
            is_aggregate: false,
        }
    }

    // --- releases materialized from ingest ---

    // `make_event` carries no fingerprint, no tags and no session buckets, so
    // these tests also pin `Accumulators::is_empty` counting the releases map --
    // drop that and the flush short-circuits and writes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingested_release_becomes_a_release_row() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        for (id, ts) in [("rel1", 5000), ("rel2", 9000), ("rel3", 7000)] {
            let mut e = make_event(id);
            e.release = Some("app@2.0".to_string());
            e.timestamp = ts;
            insert_event(&pool, &e).await.unwrap();
            acc.accumulate(&e);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let row: (String, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT version, first_event, last_event FROM releases WHERE project_id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "app@2.0");
        assert_eq!(row.1, Some(5000), "earliest event timestamp");
        assert_eq!(row.2, Some(9000), "latest event timestamp");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingest_fills_event_span_on_a_release_registered_without_one() {
        let pool = test_pool().await;

        // What a sourcemap upload leaves behind: version only, no event span.
        let info = crate::queries::releases::ReleaseUpsert {
            version: "app@3.0",
            commit_sha: None,
            date_released: None,
            first_event: None,
            last_event: None,
            new_groups: 0,
        };
        crate::queries::releases::upsert_release(&pool, 1, &info)
            .await
            .unwrap();

        let mut acc = Accumulators::new();
        let mut e = make_event("rel4");
        e.release = Some("app@3.0".to_string());
        e.timestamp = 4242;
        insert_event(&pool, &e).await.unwrap();
        acc.accumulate(&e);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let rows: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT first_event, last_event FROM releases WHERE version = 'app@3.0'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "upload and ingest share one row");
        // NULL-safe: sqlite's MIN/MAX would return NULL without the COALESCE.
        assert_eq!(rows[0], (Some(4242), Some(4242)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_flush_widens_the_event_span_instead_of_replacing_it() {
        let pool = test_pool().await;

        let mut acc = Accumulators::new();
        let mut late = make_event("rel5");
        late.release = Some("app@4.0".to_string());
        late.timestamp = 9000;
        insert_event(&pool, &late).await.unwrap();
        acc.accumulate(&late);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        // An older event arriving after the row exists must pull first_event
        // back, not overwrite the span with the newest value.
        let mut acc2 = Accumulators::new();
        let mut early = make_event("rel6");
        early.release = Some("app@4.0".to_string());
        early.timestamp = 5000;
        insert_event(&pool, &early).await.unwrap();
        acc2.accumulate(&early);
        flush_aggregation(&pool, &mut acc2, None).await.unwrap();

        let row: (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT first_event, last_event FROM releases WHERE version = 'app@4.0'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (Some(5000), Some(9000)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_bucket_releases_are_materialized() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        // No event-level release: only the buckets carry versions, so this
        // exercises the bucket loop rather than the `event.release` path.
        let mut e = make_session_event("relsess", "app@1.0", vec![]);
        e.release = None;
        e.session_buckets = vec![
            SessionBucket {
                release: "bucket@1.0".to_string(),
                ..bucket(0, 0, Some("u1"))
            },
            SessionBucket {
                release: "bucket@2.0".to_string(),
                ..bucket(0, 0, Some("u2"))
            },
        ];
        insert_event(&pool, &e).await.unwrap();
        acc.accumulate(&e);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let versions: Vec<(String,)> =
            sqlx::query_as("SELECT version FROM releases ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        let versions: Vec<String> = versions.into_iter().map(|r| r.0).collect();
        assert_eq!(versions, vec!["bucket@1.0", "bucket@2.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlong_release_version_is_dropped() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        let mut e = make_event("rel7");
        e.release = Some("v".repeat(201));
        insert_event(&pool, &e).await.unwrap();
        acc.accumulate(&e);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM releases")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "client-supplied versions are length-capped");
    }

    // `make_event` carries no fingerprint or release, so this also pins
    // `Accumulators::is_empty` counting the platforms map.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingest_fills_a_null_platform_and_keeps_a_set_one() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO projects (project_id, source, platform) VALUES
                (50, 'auto', NULL), (51, 'manual', 'rust')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut acc = Accumulators::new();
        for (id, project_id) in [("plat1", 50), ("plat2", 51)] {
            let mut e = make_event(id);
            e.project_id = project_id;
            e.platform = Some("native".to_string());
            insert_event(&pool, &e).await.unwrap();
            acc.accumulate(&e);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();
        assert!(acc.platforms.is_empty(), "a flush drains the platforms");

        let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT project_id, platform FROM projects WHERE project_id IN (50, 51) ORDER BY project_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (50, Some("native".to_string())),
                (51, Some("rust".to_string()))
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_flush_creates_aggregate_row() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        let s1 = make_session_event("s1", "app@1.0", vec![bucket(0, 0, Some("u1"))]);
        let s2 = make_session_event("s2", "app@1.0", vec![bucket(1, 0, Some("u2"))]);
        let s3 = make_session_event("s3", "app@1.0", vec![bucket(0, 1, Some("u1"))]);

        for e in [&s1, &s2, &s3] {
            insert_event(&pool, e).await.unwrap();
            acc.accumulate(e);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        use sqlx::Row;
        let row = sqlx::query(
            "SELECT sessions_total, sessions_crashed, sessions_errored, users_hll FROM session_aggregates WHERE project_id = 1 AND release = 'app@1.0' AND environment = 'prod'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<i64, _>("sessions_total"), 3);
        assert_eq!(row.get::<i64, _>("sessions_crashed"), 1);
        assert_eq!(row.get::<i64, _>("sessions_errored"), 1);

        let hll_blob: Vec<u8> = row.get("users_hll");
        let hll: HyperLogLog<12> = HyperLogLog::with_registers(hll_blob);
        // u1, u2 distinct
        assert_eq!(hll.count() as u64, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_update_sequence_stores_one_session_one_errored() {
        let pool = test_pool().await;
        let seen = crate::ingest::models::new_errored_sessions();
        let mut acc = Accumulators::new();
        let payloads = [
            r#"{"sid":"s1","init":true,"status":"ok","errors":0,"attrs":{"release":"app@seq"}}"#,
            r#"{"sid":"s1","status":"ok","errors":1,"attrs":{"release":"app@seq"}}"#,
            r#"{"sid":"s1","status":"ok","errors":1,"attrs":{"release":"app@seq"}}"#,
            r#"{"sid":"s1","status":"exited","errors":1,"attrs":{"release":"app@seq"}}"#,
        ];
        for (i, payload) in payloads.iter().enumerate() {
            let mut e = StorableEvent::new(
                format!("seq{i}"),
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
            insert_event(&pool, &e).await.unwrap();
            acc.accumulate(&e);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let row: (i64, i64) = sqlx::query_as(
            "SELECT sessions_total, sessions_errored FROM session_aggregates WHERE release = 'app@seq'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (1, 1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_across_days_flush_separate_rows() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();
        let day1 = 1_609_459_200; // 2021-01-01 UTC
        let day2 = day1 + 86400;

        let mk = |id: &str, ts: i64, crashed: u64| {
            let mut e = make_session_event(id, "app@day", vec![]);
            e.timestamp = ts;
            e.session_buckets = vec![SessionBucket {
                release: "app@day".to_string(),
                environment: "prod".to_string(),
                started_ts: ts,
                total: 1,
                crashed,
                errored: 0,
                errored_sid: None,
                abnormal: 0,
                did: None,
                is_aggregate: false,
            }];
            e
        };

        let events = [
            mk("dd1", day1 + 10, 0),
            mk("dd2", day1 + 20, 1),
            mk("dd3", day2 + 10, 0),
        ];
        for e in &events {
            insert_event(&pool, e).await.unwrap();
            acc.accumulate(e);
        }
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT day_bucket, sessions_total, sessions_crashed FROM session_aggregates WHERE release = 'app@day' ORDER BY day_bucket",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2, "one row per day");
        assert_eq!(rows[0], (day1, 2, 1));
        assert_eq!(rows[1], (day2, 1, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aggregate_sessions_set_has_aggregate_flag() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        let mut e = make_session_event("agg1", "app@2.0", Vec::new());
        e.item_type = ItemType::Sessions;
        e.session_buckets = vec![SessionBucket {
            release: "app@2.0".to_string(),
            environment: "prod".to_string(),
            started_ts: 1000,
            total: 100,
            crashed: 3,
            errored: 5,
            errored_sid: None,
            abnormal: 0,
            did: None,
            is_aggregate: true,
        }];

        insert_event(&pool, &e).await.unwrap();
        acc.accumulate(&e);
        flush_aggregation(&pool, &mut acc, None).await.unwrap();

        let row: (i64, i64) = sqlx::query_as(
            "SELECT sessions_total, has_aggregate FROM session_aggregates WHERE release = 'app@2.0'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 100);
        assert_eq!(row.1, 1);
    }

    /// Regression: a batch containing only sessions (no fingerprints) must
    /// still flush its aggregates -- the early-return guard previously skipped it.
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_only_batch_flushes() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        let s1 = make_session_event(
            "only1",
            "app@3.0",
            vec![SessionBucket {
                release: "app@3.0".to_string(),
                environment: "prod".to_string(),
                started_ts: 1000,
                total: 1,
                crashed: 0,
                errored: 0,
                errored_sid: None,
                abnormal: 0,
                did: None,
                is_aggregate: false,
            }],
        );

        let mut batch = vec![WriteMsg::Event(s1)];
        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);

        let row: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM session_aggregates WHERE release = 'app@3.0'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1, "session-only batch must flush its aggregate row");
    }

    // --- transactions ---

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    fn make_transaction_event(event_id: &str, payload: &serde_json::Value) -> StorableEvent {
        let raw = serde_json::to_vec(payload).unwrap();
        let mut e = StorableEvent::new(
            event_id.to_string(),
            ItemType::Transaction,
            raw.clone(),
            1,
            "k".to_string(),
        );
        crate::ingest::envelope::extract_fields_for_test(&raw, &ItemType::Transaction, &mut e);
        e
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_yields_no_issue_but_rolls_up() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        let payload = serde_json::json!({
            "event_id": "txn1",
            "type": "transaction",
            "transaction": "/api/orders",
            "start_timestamp": 1700000000.0,
            "timestamp": 1700000000.5,
            "measurements": {"duration": {"value": 500.0, "unit": "millisecond"}},
            "contexts": {"trace": {"trace_id": "trace-abc", "span_id": "root", "status": "ok"}},
            "spans": [
                {"span_id": "c1", "trace_id": "trace-abc", "parent_span_id": "root",
                 "op": "db.query", "description": "SELECT 1",
                 "start_timestamp": 1700000000.1, "timestamp": 1700000000.2, "status": "ok"},
                {"span_id": "c2", "trace_id": "trace-abc", "parent_span_id": "root",
                 "op": "http.client", "description": "GET /x",
                 "start_timestamp": 1700000000.2, "timestamp": 1700000000.4, "status": "ok"},
                {"span_id": "c3", "parent_span_id": "root",
                 "op": "cache.get", "description": "redis",
                 "start_timestamp": 1700000000.3, "timestamp": 1700000000.35, "status": "ok"}
            ]
        });
        let e = make_transaction_event("txn1", &payload);
        assert!(e.fingerprint.is_none(), "transactions get no fingerprint");

        let mut batch = vec![WriteMsg::Event(e)];
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);
        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);

        // No issue row produced.
        let issues: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM issues")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(issues.0, 0);

        // transaction_metrics populated.
        let tm: (i64, i64, i64) = sqlx::query_as(
            "SELECT count, sum_duration_ms, failed_count FROM transaction_metrics \
             WHERE project_id = 1 AND transaction_name = '/api/orders'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tm.0, 1);
        assert_eq!(tm.1, 500);
        assert_eq!(tm.2, 0);

        // 3 child spans extracted, each with non-null start_ms and the trace_id
        // (c3 inherits from the parent transaction).
        let spans: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT span_id, trace_id, start_ms FROM spans WHERE trace_id = 'trace-abc' ORDER BY span_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(spans.len(), 3, "3 child spans, no synthesized root");
        for (_, tid, start_ms) in &spans {
            assert_eq!(tid.as_deref(), Some("trace-abc"));
            assert!(start_ms.is_some(), "start_ms must be set for waterfalls");
        }

        // No root span row synthesized (root has no span_id of its own here).
        let root: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM spans WHERE span_id = 'root'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(root.0, 0);
    }

    /// A log batch parsed from an envelope must land as one row per entry,
    /// each individually zstd-compressed, via the pre-extracted entries
    /// (no payload re-parse at flush).
    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn log_batch_flushes_per_entry_compressed_rows() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();

        let body = b"{}\n{\"type\":\"log\"}\n{\"items\":[{\"body\":\"first\",\"level\":\"warn\",\"trace_id\":\"t1\"},{\"body\":\"second\",\"level\":\"error\"}]}\n";
        let auth = crate::ingest::auth::SentryAuth {
            sentry_key: "k".to_string(),
        };
        let parsed = crate::ingest::envelope::parse(body, 1, &auth).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert!(parsed.events[0].log_entries.is_some());

        let mut batch: Vec<WriteMsg> = parsed.events.into_iter().map(WriteMsg::Event).collect();
        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);

        let rows: Vec<LogRow> =
            sqlx::query_as("SELECT payload, level, body, trace_id FROM logs ORDER BY body")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 2, "one row per log entry");
        assert_eq!(rows[0].1.as_deref(), Some("warning"));
        assert_eq!(rows[0].2.as_deref(), Some("first"));
        assert_eq!(rows[0].3.as_deref(), Some("t1"));
        assert_eq!(rows[1].1.as_deref(), Some("error"));

        // Stored payload stays an individually zstd-compressed entry.
        let entry: serde_json::Value =
            serde_json::from_slice(&zstd::decode_all(rows[0].0.as_slice()).unwrap()).unwrap();
        assert_eq!(entry.get("body").and_then(|v| v.as_str()), Some("first"));
    }

    type SpanTableRow = (
        String,
        i64,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    );

    type LogTableRow = (
        Vec<u8>,
        i64,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parsed_span_and_log_batch_store_their_rows() {
        let pool = test_pool().await;
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let span = serde_json::json!({
            "span_id": "5b1c2d3e4f506172", "trace_id": trace,
            "parent_span_id": "00f067aa0ba902b7", "op": "db.query",
            "description": "SELECT 1", "status": "ok",
            "start_timestamp": 1_700_000_000.0, "timestamp": 1_700_000_001.5,
            "release": "leo@1.0", "environment": "prod",
        });
        let first = serde_json::json!({
            "timestamp": 1_700_000_100, "level": "warn", "body": "first",
            "trace_id": trace, "span_id": "5b1c2d3e4f506172", "attributes": {"k": "v"},
        });
        let second =
            serde_json::json!({"timestamp": 1_700_000_200, "level": "error", "body": "second"});
        let logs = serde_json::json!({"items": [first.clone(), second.clone()]});
        let body = format!("{{}}\n{{\"type\":\"span\"}}\n{span}\n{{\"type\":\"log\"}}\n{logs}\n");
        let auth = crate::ingest::auth::SentryAuth {
            sentry_key: "k".to_string(),
        };
        let parsed = crate::ingest::envelope::parse(body.as_bytes(), 1, &auth).unwrap();
        assert_eq!(parsed.events.len(), 2);
        flush_msgs(
            &pool,
            parsed.events.into_iter().map(WriteMsg::Event).collect(),
        )
        .await;

        let spans: Vec<SpanTableRow> = sqlx::query_as(
            "SELECT span_id, project_id, public_key, timestamp, release, environment, trace_id, \
             parent_span_id, op, description, status, duration_ms, start_ms FROM spans",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(spans.len(), 1);
        let r = spans.into_iter().next().unwrap();
        assert_eq!(
            (r.0, r.1, r.2, r.3, r.4, r.5, r.6),
            (
                "5b1c2d3e4f506172".to_string(),
                1,
                "k".to_string(),
                1_700_000_002,
                s("leo@1.0"),
                s("prod"),
                s(trace),
            )
        );
        assert_eq!(
            (r.7, r.8, r.9, r.10, r.11, r.12),
            (
                s("00f067aa0ba902b7"),
                s("db.query"),
                s("SELECT 1"),
                s("ok"),
                Some(1500),
                Some(1_700_000_000_000),
            )
        );

        let rows: Vec<LogTableRow> = sqlx::query_as(
            "SELECT payload, project_id, public_key, timestamp, release, environment, trace_id, \
             span_id, level, body, attributes FROM logs ORDER BY timestamp",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        let decoded: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| serde_json::from_slice(&zstd::decode_all(r.0.as_slice()).unwrap()).unwrap())
            .collect();
        assert_eq!(decoded, vec![first, second]);
        let columns: Vec<_> = rows
            .into_iter()
            .map(|r| (r.1, r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10))
            .collect();
        assert_eq!(
            columns,
            vec![
                (
                    1,
                    "k".to_string(),
                    1_700_000_100,
                    None,
                    None,
                    s(trace),
                    s("5b1c2d3e4f506172"),
                    s("warning"),
                    s("first"),
                    s(r#"{"k":"v"}"#),
                ),
                (
                    1,
                    "k".to_string(),
                    1_700_000_200,
                    None,
                    None,
                    None,
                    None,
                    s("error"),
                    s("second"),
                    None,
                ),
            ]
        );
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_hour_rows_merge_in_list() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        let now = chrono::Utc::now().timestamp();
        // Two events in different hours, same transaction name.
        let mk = |id: &str, ts: i64, dur: f64, status: &str| {
            let payload = serde_json::json!({
                "event_id": id, "type": "transaction", "transaction": "/api/x",
                "start_timestamp": ts as f64, "timestamp": ts as f64 + dur / 1000.0,
                "measurements": {"duration": {"value": dur, "unit": "millisecond"}},
                "contexts": {"trace": {"trace_id": id, "status": status}},
            });
            let mut e = make_transaction_event(id, &payload);
            e.timestamp = ts;
            e
        };
        let mut batch = vec![
            WriteMsg::Event(mk("t1", now - 4000, 100.0, "ok")),
            WriteMsg::Event(mk("t2", now - 100, 200.0, "internal_error")),
        ];
        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);

        let summaries =
            crate::queries::transactions::list_transactions(&pool, 1, now - 86400, "count", None)
                .await
                .unwrap();
        assert_eq!(summaries.len(), 1);
        let s = &summaries[0];
        assert_eq!(s.name, "/api/x");
        assert_eq!(s.count, 2);
        assert!(
            (s.failure_rate - 50.0).abs() < 0.01,
            "failure_rate={}",
            s.failure_rate
        );
        assert!(s.p95_ms >= s.p50_ms);
    }

    /// Two writers with overlapping fingerprints must aggregate exactly like
    /// one: deltas split across shards, merged without loss or double count.
    /// Covers the round-robin sharding plus (on Postgres) the split pipeline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_writer_overlapping_fingerprints_aggregate_exactly() {
        let pool = test_pool().await;
        let (handle, _join) = spawn(pool.clone(), None, test_stats(), 2, BATCH_SIZE)
            .await
            .unwrap();

        for i in 0..200 {
            let mut e = make_event(&format!("mw{i}"));
            e.fingerprint = Some(format!("mw_fp_{}", i % 4));
            e.user_identifier = Some(format!("mw-user-{}", i % 10));
            handle.send_event(e).unwrap();
        }

        // Batch inserts plus at least one aggregation timer flush.
        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        let _ = handle.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events WHERE event_id LIKE 'mw%'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 200, "all events must persist");

        use sqlx::Row;
        for fp_i in 0..4 {
            let row = sqlx::query(crate::db::sql!(
                "SELECT event_count, user_hll FROM issues WHERE fingerprint = ?1"
            ))
            .bind(format!("mw_fp_{fp_i}"))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                row.get::<i64, _>("event_count"),
                50,
                "each fingerprint counted exactly once per event"
            );
            // Users cycle i % 10 within i % 4 == fp_i: 5 distinct per fingerprint.
            let hll_blob: Vec<u8> = row.get("user_hll");
            let hll: HyperLogLog<12> = HyperLogLog::with_registers(hll_blob);
            assert_eq!(hll.count() as u64, 5, "distinct users per fingerprint");
        }
    }

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn instances_sorted_by_duration_nulls_last() {
        let pool = test_pool().await;
        let mut acc = Accumulators::new();
        acc.last_flush = std::time::Instant::now() - std::time::Duration::from_secs(2);

        let mk = |id: &str, dur: Option<f64>| {
            let mut payload = serde_json::json!({
                "event_id": id, "type": "transaction", "transaction": "/api/y",
                "start_timestamp": 1700000000.0, "timestamp": 1700000001.0,
                "contexts": {"trace": {"trace_id": id, "status": "ok"}},
            });
            if let Some(d) = dur {
                payload["measurements"] = serde_json::json!({"duration": {"value": d}});
            } else {
                // Strip timestamps so no duration can be derived.
                payload["start_timestamp"] = serde_json::Value::Null;
                payload["timestamp"] = serde_json::Value::Null;
            }
            let mut e = make_transaction_event(id, &payload);
            e.timestamp = 1700000000;
            e
        };

        let mut batch = vec![
            WriteMsg::Event(mk("slow", Some(900.0))),
            WriteMsg::Event(mk("fast", Some(50.0))),
            WriteMsg::Event(mk("none", None)),
        ];
        assert!(flush_batch(&pool, &mut batch, &mut acc, None).await);

        let page = crate::queries::types::Page::new(Some(0), Some(25));
        let result =
            crate::queries::transactions::list_transaction_instances(&pool, 1, "/api/y", 0, &page)
                .await
                .unwrap();
        assert_eq!(result.total, 3);
        assert_eq!(result.items[0].event_id, "slow");
        assert_eq!(result.items[1].event_id, "fast");
        assert_eq!(result.items[2].event_id, "none");
        assert!(result.items[2].duration_ms.is_none());
    }

    // --- shutdown drain ---

    fn drain_event(id: &str) -> WriteMsg {
        let mut e = make_event(id);
        e.fingerprint = Some(format!("{id}_fp"));
        WriteMsg::Event(e)
    }

    /// Runs the writer pipeline over a prefilled channel whose sender stays open, so only an empty queue ends the drain; returns the bytes still reserved.
    async fn run_writer_over(pool: &DbPool, msgs: Vec<WriteMsg>, batch_cap: usize) -> usize {
        let (tx, rx) = tokio::sync::mpsc::channel::<WriteMsg>(msgs.len().max(1));
        let queued = AtomicUsize::new(batch_bytes(&msgs));
        for m in msgs {
            tx.try_send(m).unwrap_or_else(|_| panic!("prefill fits"));
        }
        let stats = test_stats();
        let token = tokio_util::sync::CancellationToken::new();
        let run = async {
            #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
            writer_loop(pool, rx, None, &stats, &queued, &token, batch_cap).await;
            #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
            {
                let (agg_tx, agg_rx) = tokio::sync::mpsc::channel::<Accumulators>(256);
                insert_worker_loop(pool, rx, agg_tx, &stats, &queued, &token, batch_cap).await;
                aggregation_loop(pool, agg_rx, None).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("writer must stop once the queue is empty");
        drop(tx);
        queued.load(Ordering::Relaxed)
    }

    async fn count_events(pool: &DbPool, ids: &[&str]) -> i64 {
        let mut n = 0;
        for id in ids {
            if db::get_event(pool, id).await.unwrap().is_some() {
                n += 1;
            }
        }
        n
    }

    async fn issue_count(pool: &DbPool, fingerprint: &str) -> i64 {
        let row: (i64,) = sqlx::query_as(db::sql!(
            "SELECT COUNT(*) FROM issues WHERE fingerprint = ?1"
        ))
        .bind(fingerprint)
        .fetch_one(pool)
        .await
        .unwrap();
        row.0
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_queued_after_the_sentinel_are_flushed() {
        let pool = test_pool().await;
        let msgs = vec![
            drain_event("drain_a"),
            WriteMsg::Shutdown,
            drain_event("drain_b"),
            drain_event("drain_c"),
        ];
        let left = run_writer_over(&pool, msgs, 2).await;

        assert_eq!(
            count_events(&pool, &["drain_a", "drain_b", "drain_c"]).await,
            3
        );
        assert_eq!(
            issue_count(&pool, "drain_b_fp").await,
            1,
            "the final aggregation flush must cover drained events"
        );
        assert_eq!(left, 0, "drained messages must release their bytes");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sentinel_first_still_drains() {
        let pool = test_pool().await;
        let msgs = vec![
            WriteMsg::Shutdown,
            drain_event("first_a"),
            WriteMsg::Shutdown,
            drain_event("first_b"),
        ];
        let left = run_writer_over(&pool, msgs, BATCH_SIZE).await;

        assert_eq!(count_events(&pool, &["first_a", "first_b"]).await, 2);
        assert_eq!(issue_count(&pool, "first_b_fp").await, 1);
        assert_eq!(left, 0);
    }

    // --- postgres split pipeline ---

    /// The insert-only flush commits event and per-entry log rows (each entry
    /// its own zstd frame) and hands back the batch scratch; the issue row is
    /// left for the aggregation task.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_flush_batch_insert_only_inserts_and_returns_scratch() {
        use flush::flush_batch_insert_only;

        let pool = test_pool().await;

        let mut e = make_event("pg_ins1");
        e.fingerprint = Some("pg_ins_fp".to_string());

        let body = b"{}\n{\"type\":\"log\"}\n{\"items\":[{\"body\":\"first\",\"level\":\"warn\",\"trace_id\":\"t1\"},{\"body\":\"second\",\"level\":\"error\"}]}\n";
        let auth = crate::ingest::auth::SentryAuth {
            sentry_key: "k".to_string(),
        };
        let parsed = crate::ingest::envelope::parse(body, 1, &auth).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert!(parsed.events[0].log_entries.is_some());

        let mut batch = vec![WriteMsg::Event(e)];
        batch.extend(parsed.events.into_iter().map(WriteMsg::Event));

        let scratch = flush_batch_insert_only(&pool, &mut batch)
            .await
            .expect("insert-only flush must succeed");
        assert!(!scratch.is_empty());
        assert_eq!(
            scratch
                .issues
                .get(&(1, "pg_ins_fp".to_string()))
                .map(|d| d.event_count),
            Some(1)
        );

        let event = db::get_event(&pool, "pg_ins1").await.unwrap();
        assert!(event.is_some(), "event row must be committed");

        let rows: Vec<LogRow> =
            sqlx::query_as("SELECT payload, level, body, trace_id FROM logs ORDER BY body")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 2, "one row per log entry");
        assert_eq!(rows[0].1.as_deref(), Some("warning"));
        assert_eq!(rows[0].2.as_deref(), Some("first"));
        assert_eq!(rows[0].3.as_deref(), Some("t1"));
        assert_eq!(rows[1].1.as_deref(), Some("error"));
        let entry: serde_json::Value =
            serde_json::from_slice(&zstd::decode_all(rows[0].0.as_slice()).unwrap()).unwrap();
        assert_eq!(entry.get("body").and_then(|v| v.as_str()), Some("first"));

        let issues: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM issues WHERE fingerprint = 'pg_ins_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(issues.0, 0, "no aggregation SQL runs on the insert path");
    }

    /// Postgres rejects `\0` in text and oversized index rows; one such event
    /// must not take down the batch or the aggregation flush after it.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_poisoned_text_does_not_fail_the_batch() {
        use flush::flush_batch_insert_only;

        let pool = test_pool().await;

        // Pseudo-random so Postgres can't compress the index row under its limit.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let long_txn: String = (0..3000)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                char::from(b'a' + ((seed >> 33) % 26) as u8)
            })
            .collect();
        let event = serde_json::json!({
            "event_id": "pgpoison00000000000000000000000a",
            "message": "boom\u{0}here",
            "transaction": long_txn,
            "tags": {"re\u{0}gion": "e\u{0}u"},
        });
        let txn = serde_json::json!({
            "event_id": "pgpoison00000000000000000000000b",
            "type": "transaction",
            "transaction": long_txn,
            "start_timestamp": 1_700_000_000.0,
            "timestamp": 1_700_000_001.0,
            "contexts": {"trace": {
                "trace_id": "0af7651916cd43dd8448eb211c80319c",
                "op": "http\u{0}.server",
                "status": "o\u{0}k",
            }},
        });
        let body =
            format!("{{}}\n{{\"type\":\"event\"}}\n{event}\n{{\"type\":\"transaction\"}}\n{txn}\n");
        let auth = crate::ingest::auth::SentryAuth {
            sentry_key: "k".to_string(),
        };
        let parsed = crate::ingest::envelope::parse(body.as_bytes(), 1, &auth).unwrap();
        assert_eq!(parsed.events.len(), 2);

        let mut batch: Vec<WriteMsg> = parsed
            .events
            .into_iter()
            .map(|mut e| {
                crate::ingest::enrich::enrich_event(&mut e);
                WriteMsg::Event(e)
            })
            .collect();
        batch.push(WriteMsg::Event(make_event("pg_poison_clean")));

        let mut scratch = flush_batch_insert_only(&pool, &mut batch)
            .await
            .expect("poisoned text must not fail the batch");
        assert!(!scratch.is_empty());
        flush_aggregation(&pool, &mut scratch, None)
            .await
            .expect("aggregation flush must succeed");

        let events: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM events WHERE event_id IN \
             ('pgpoison00000000000000000000000a', 'pgpoison00000000000000000000000b', 'pg_poison_clean')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events.0, 3);
        let issues: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM issues WHERE title = 'boomhere'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(issues.0, 1);
        let tags: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM issue_tag_values WHERE tag_key = 'region' AND tag_value = 'eu'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tags.0, 1);
    }

    /// Two maximal client-report quantities must not overflow the BIGINT rollup.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_client_report_overflow_flushes_twice() {
        use crate::queries::client_reports::MAX_OUTCOME_QUANTITY;

        let pool = test_pool().await;
        let auth = crate::ingest::auth::SentryAuth {
            sentry_key: "k".to_string(),
        };
        let body = b"{}\n{\"type\":\"client_report\"}\n{\"timestamp\":1700000000,\"discarded_events\":[{\"category\":\"pg_overflow\",\"reason\":\"sample_rate\",\"quantity\":9223372036854775807}]}\n";

        for _ in 0..2 {
            let parsed = crate::ingest::envelope::parse(body, 1, &auth).unwrap();
            assert_eq!(parsed.events.len(), 1);
            let mut acc = Accumulators::new();
            for e in &parsed.events {
                assert_eq!(e.item_type, crate::ingest::models::ItemType::ClientReport);
                assert!(insert_event(&pool, e).await.unwrap());
                acc.accumulate(e);
            }
            flush_aggregation(&pool, &mut acc, None)
                .await
                .expect("client-report flush must succeed");
        }

        let row: (i64,) = sqlx::query_as(
            "SELECT CAST(SUM(quantity) AS BIGINT) FROM client_report_outcomes \
             WHERE category = 'pg_overflow'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, i64::try_from(2 * MAX_OUTCOME_QUANTITY).unwrap());
    }

    /// A delta Postgres keeps rejecting is dropped after the window, not retried forever.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_poisoned_delta_is_dropped_after_the_window() {
        let pool = test_pool().await;

        let mut first = make_event("pg_giveup_1");
        first.fingerprint = Some("pg_giveup_poison".to_string());
        assert!(insert_event(&pool, &first).await.unwrap());
        let mut acc = Accumulators::new();
        acc.accumulate(&first);
        flush_aggregation(&pool, &mut acc, None)
            .await
            .expect("first flush creates the issue");

        // `issues.event_count` adds unsaturated, so the next delta overflows BIGINT.
        sqlx::query("UPDATE issues SET event_count = $1 WHERE fingerprint = 'pg_giveup_poison'")
            .bind(i64::MAX)
            .execute(&pool)
            .await
            .unwrap();

        let mut second = make_event("pg_giveup_2");
        second.fingerprint = Some("pg_giveup_poison".to_string());
        assert!(insert_event(&pool, &second).await.unwrap());
        acc.accumulate(&second);
        let err = flush_aggregation(&pool, &mut acc, None)
            .await
            .expect_err("second flush overflows BIGINT");
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
        assert!(!acc.is_empty(), "delta is kept inside the window");
        assert!(acc.failing_since.is_some());

        acc.failing_since = give_up_backdated();
        assert!(flush_aggregation(&pool, &mut acc, None).await.is_err());
        assert!(acc.is_empty(), "delta is dropped after the window");

        let mut e = make_event("pg_giveup_ok");
        e.fingerprint = Some("pg_giveup_fp".to_string());
        assert!(insert_event(&pool, &e).await.unwrap());
        acc.accumulate(&e);
        flush_aggregation(&pool, &mut acc, None)
            .await
            .expect("a later delta flushes");

        let issue: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'pg_giveup_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(issue.0, 1);
        let stored: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'pg_giveup_poison'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored.0, i64::MAX, "the rejected delta never landed");
    }

    /// Closing the scratch channel makes the aggregation task flush what it
    /// holds before exiting.
    #[cfg(all(feature = "postgres", not(feature = "sqlite")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_aggregation_loop_flushes_on_channel_close() {
        let pool = test_pool().await;

        let mut e = make_event("pg_agg1");
        e.fingerprint = Some("pg_agg_fp".to_string());
        assert!(insert_event(&pool, &e).await.unwrap());
        let mut scratch = Accumulators::new();
        scratch.accumulate(&e);

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(scratch).await.unwrap();
        drop(tx);
        aggregation_loop(&pool, rx, None).await;

        let row: (i64,) =
            sqlx::query_as("SELECT event_count FROM issues WHERE fingerprint = 'pg_agg_fp'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);
    }
}
