use std::future::Future;

use tokio::sync::Semaphore;

/// Payloads above this run CPU-bound work (compression, envelope JSON parse) via `block_in_place` instead of inline on the async worker.
pub const INLINE_CPU_MAX_BYTES: usize = 64 * 1024;

/// Admits one [`run_to_completion`] task at a time, so deletes don't compete with each other for the write lock.
static DELETES: Semaphore = Semaphore::const_new(1);

/// Runs a delete in its own task, so it finishes when the caller is dropped.
/// `fut` must not call this again: it would wait for the permit it runs under.
pub async fn run_to_completion<T: Send + 'static>(
    fut: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::spawn(async move {
        let _permit = DELETES.acquire().await?;
        fut.await
    })
    .await?
}

pub mod crypto;
pub mod encoding;
pub mod network;
pub mod sliding_window;
pub mod ssrf;
pub mod stats;
pub mod throttle;
pub mod version;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn deletes_run_one_at_a_time() {
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        let delete = || {
            run_to_completion(async {
                let alongside = RUNNING.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                RUNNING.fetch_sub(1, Ordering::SeqCst);
                Ok(alongside)
            })
        };
        let (a, b, c) = tokio::join!(delete(), delete(), delete());
        assert_eq!([a.unwrap(), b.unwrap(), c.unwrap()], [0, 0, 0]);
    }
}
