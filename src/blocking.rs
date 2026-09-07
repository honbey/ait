use crate::error::BlockingError;
use tokio::time::{Duration, timeout};

/// How long a caller waits for a blocking task before giving up.
///
/// Giving up does not stop the task: `spawn_blocking` has no cancellation, so
/// one that outlives this deadline keeps its thread until it finishes. What
/// frees the thread is the bound underneath - SQLite's `busy_timeout` and the
/// DuckDB watchdog both abort the operation itself. This deadline only stops a
/// caller from waiting forever behind a task that is stuck.
pub(crate) const BLOCKING_TIMEOUT: Duration = Duration::from_secs(30);

/// Run a blocking operation (DB IO) on a dedicated blocking thread so it does
/// not stall the tokio async executor.
///
/// `Database` is one SQLite writer plus a pool of readers, each an
/// `Arc<Mutex<Connection>>`. All database operations must go through this
/// helper because acquiring one of those mutexes can block: doing it on a
/// tokio worker thread stalls every other task on that thread (including
/// in-flight proxy streams). Readers are handed out by scanning for a free
/// one first, so a caller only waits when the whole pool is busy.
///
/// Returns `Err(BlockingError::Timeout)` if the task has not completed within
/// [`BLOCKING_TIMEOUT`] - the task itself keeps running - or
/// `Err(BlockingError::Join)` if it panicked.
pub async fn run_blocking<T, F>(f: F) -> Result<T, BlockingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    timeout(BLOCKING_TIMEOUT, tokio::task::spawn_blocking(f))
        .await
        .map_err(|_| BlockingError::Timeout)?
        .map_err(BlockingError::Join)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_result_from_blocking_task() {
        let result = run_blocking(|| 2 + 2).await.unwrap();
        assert_eq!(result, 4);
    }

    #[tokio::test]
    async fn panicking_task_returns_join_error() {
        let err = run_blocking(|| panic!("boom")).await.unwrap_err();
        assert!(matches!(err, BlockingError::Join(_)));
    }
}
