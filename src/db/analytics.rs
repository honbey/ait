use duckdb::Connection;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::{debug, error, warn};

use super::models::{
    BucketEntry, ModelDistEntry, OverviewMetrics, ProxyLogQueryParams, ProxyLogQueryResult,
    TokenDistEntry,
};
use super::watchdog::QueryWatchdog;

mod queries;

use queries::{
    model_dist_impl, overview_impl, query_proxy_logs_impl, requests_impl, token_dist_impl,
    tokens_impl,
};

/// Failure surfaced to callers instead of a silently empty (HTTP 200) result,
/// so the frontend can distinguish "no data" from "query failed".
#[derive(Debug, Clone, Copy)]
pub enum AnalyticsError {
    /// The query outlived its deadline: `analytics_timeout_secs`, or
    /// `proxy_log_timeout_secs` for the log list.
    Timeout,
    /// The queue is at its depth limit, so the request was refused rather
    /// than queued behind scans that would outlive its caller.
    Busy,
    /// The worker is gone (channel closed) or the waiter was dropped.
    Unavailable,
    /// DuckDB rejected the query. The detail is logged by the worker and is
    /// deliberately not carried here: the admin API is unauthenticated, so
    /// driver error text must not reach a response body.
    Failed,
}

impl std::fmt::Display for AnalyticsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AnalyticsError::Timeout => write!(f, "analytics query timed out"),
            AnalyticsError::Busy => write!(f, "analytics service busy"),
            AnalyticsError::Unavailable => write!(f, "analytics service unavailable"),
            AnalyticsError::Failed => write!(f, "analytics query failed"),
        }
    }
}

impl std::error::Error for AnalyticsError {}

impl AnalyticsError {
    pub fn into_response(self) -> (axum::http::StatusCode, axum::Json<crate::error::AitError>) {
        // One status for every failure here, and it is the one `acquire_gate`
        // already returns for a saturated gate: both mean "no capacity for
        // this right now, retry", and a caller should not have to tell local
        // saturation apart to know that.
        //
        // A full queue used to be 429. That status claims the caller is being
        // rate limited - send less and it clears - and nothing here counts
        // requests per client: the queue is full because the DuckDB workers
        // are busy. Agreeing on 503 also puts these answers under the
        // `Retry-After` layer in `main`, which only stamps 503, so a refused
        // query now says when to come back instead of just "not now".
        //
        // Through `AitError::status` and `into_response` rather than a struct
        // literal: that is where the in-flight request id is stamped in, and
        // these are the only admin errors the console cannot correlate without
        // it.
        crate::error::AitError::status(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            self.to_string(),
        )
        .into_response()
    }
}

/// Upper bound on analytics workers: past this, concurrent scans fight over
/// the configured memory ceiling instead of finishing sooner.
const MAX_ANALYTICS_WORKERS: usize = 8;

/// LRU bound for cached prepared statements. The static aggregate queries
/// occupy three slots; the rest absorbs the `query_proxy_logs` variants,
/// whose SQL text varies with the active filters.
const STATEMENT_CACHE_CAPACITY: usize = 32;

/// Depth of the request queue shared by all analytics workers.
///
/// The queue used to be unbounded: a burst larger than the workers could drain
/// grew into a backlog of queries whose callers had already timed out, each
/// one still pinned in memory and still costing a full scan. Past this depth a
/// request is refused instead of queued - failing fast beats holding work
/// nobody will read.
const QUEUE_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct Analytics {
    tx: mpsc::SyncSender<QueuedRequest>,
    /// Worker side of the same queue, kept so `shutdown` can drop what is
    /// still pending instead of blocking to hand a Shutdown over.
    rx: Arc<Mutex<mpsc::Receiver<QueuedRequest>>>,
    handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    timeout: Duration,
    /// Longer leash for the proxy-log list: it counts and sorts over the
    /// filtered table rather than reading a handful of aggregates.
    proxy_log_timeout: Duration,
}

/// What a worker sends back: the query result, or the reason there is none.
/// Carrying the error keeps a failed query from looking like an empty table.
type WorkerResult<T> = Result<T, AnalyticsError>;

enum AnalyticsRequest {
    Requests {
        start_ts: i64,
        end_ts: i64,
        resp: oneshot::Sender<WorkerResult<Vec<BucketEntry>>>,
    },
    Tokens {
        start_ts: i64,
        end_ts: i64,
        resp: oneshot::Sender<WorkerResult<Vec<BucketEntry>>>,
    },
    ModelDist {
        start_ts: i64,
        end_ts: i64,
        resp: oneshot::Sender<WorkerResult<Vec<ModelDistEntry>>>,
    },
    TokenDist {
        start_ts: i64,
        end_ts: i64,
        resp: oneshot::Sender<WorkerResult<Vec<TokenDistEntry>>>,
    },
    QueryProxyLogs {
        params: Box<ProxyLogQueryParams>,
        resp: oneshot::Sender<WorkerResult<ProxyLogQueryResult>>,
    },
    Overview {
        start_ts: i64,
        end_ts: i64,
        resp: oneshot::Sender<WorkerResult<OverviewMetrics>>,
    },
    Shutdown,
}

/// A request plus the instant its caller stops waiting for the answer.
///
/// `timeout` on the caller side only abandons the wait; the request stays in
/// the queue either way. Carrying the deadline lets the worker skip work whose
/// result has no reader left, which is what keeps a backlog from turning into
/// a pile of scans that run to completion for nobody.
struct QueuedRequest {
    /// `None` for `Shutdown`, which must be observed however late it lands.
    deadline: Option<Instant>,
    kind: AnalyticsRequest,
}

/// What to tell a caller whose request never reached the queue.
///
/// A full queue is refused work and worth retrying; a closed one means the
/// service is going away, so retrying is pointless.
fn queue_send_error(error: mpsc::TrySendError<QueuedRequest>) -> AnalyticsError {
    match error {
        mpsc::TrySendError::Full(_) => {
            // A load signal, not a fault. The dashboard polls several of
            // these at once and retries on 503, so warning per refusal turns
            // one busy stretch into a wall of identical lines.
            debug!("[analytics] queue full, request refused");
            AnalyticsError::Busy
        }
        mpsc::TrySendError::Disconnected(_) => {
            warn!("[analytics] queue closed, request dropped");
            AnalyticsError::Unavailable
        }
    }
}

macro_rules! analytics_method {
    ($name:ident, $variant:ident, $ret:ty) => {
        pub async fn $name(&self, start_ts: i64, end_ts: i64) -> Result<$ret, AnalyticsError> {
            let (resp, rx) = oneshot::channel();
            let deadline = Instant::now() + self.timeout;
            if let Err(e) = self.tx.try_send(QueuedRequest {
                deadline: Some(deadline),
                kind: AnalyticsRequest::$variant {
                    start_ts,
                    end_ts,
                    resp,
                },
            }) {
                return Err(queue_send_error(e));
            }
            match timeout(self.timeout, rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => {
                    warn!("[analytics] {} oneshot cancelled", stringify!($name));
                    Err(AnalyticsError::Unavailable)
                }
                Err(_) => {
                    warn!("[analytics] {} timed out", stringify!($name));
                    Err(AnalyticsError::Timeout)
                }
            }
        }
    };
}

/// Run a query, containing any panic.
///
/// The worker thread owns the DuckDB connection, so a panic would unwind past
/// the receive loop and permanently fail every subsequent analytics query.
/// `None` means the query panicked; the caller then drops the response sender,
/// which the public methods report as [`AnalyticsError::Unavailable`].
fn run_guarded<T>(label: &str, query: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(query)) {
        Ok(value) => Some(value),
        Err(_) => {
            error!("[analytics] {label} panicked");
            None
        }
    }
}

/// Run a query under the worker's deadline, if the watchdog is armed.
fn run_query<T>(
    watchdog: &Option<QueryWatchdog>,
    deadline: Option<Instant>,
    resp: oneshot::Sender<WorkerResult<T>>,
    label: &str,
    query: impl FnOnce() -> Result<T, duckdb::Error>,
) {
    match watchdog {
        // Hand the watchdog whatever the caller has left, when that is the
        // tighter of the two deadlines. A request can pass the queue check
        // and still outlive its caller while running; the scan would then
        // finish for nobody and hold the worker for the full query timeout.
        Some(watchdog) => {
            let remaining = deadline.map(|due| due.saturating_duration_since(Instant::now()));
            watchdog.run_with(remaining, || send_result(resp, label, query))
        }
        None => send_result(resp, label, query),
    }
}

/// Reply with the query outcome.
///
/// A DuckDB failure becomes [`AnalyticsError::Failed`] so the caller can tell
/// "query broken" from "no rows": returning an empty result instead used to
/// render as a dashboard full of zeros.
fn send_result<T>(
    resp: oneshot::Sender<WorkerResult<T>>,
    label: &str,
    query: impl FnOnce() -> Result<T, duckdb::Error>,
) {
    let result = match run_guarded(label, query) {
        Some(Ok(value)) => Ok(value),
        Some(Err(e)) => {
            warn!("[analytics] {label} failed: {e}");
            Err(AnalyticsError::Failed)
        }
        // Panic: drop the sender so the caller reports the worker as gone.
        None => return,
    };
    let _ = resp.send(result);
}

impl Analytics {
    /// Workers each own a DuckDB connection, so they never conflict with the
    /// log worker's writes and a heavy `query_proxy_logs` no longer blocks a
    /// concurrent `/api/stats`.
    ///
    /// `workers` is expected to have been clamped by config validation.
    pub fn new(
        conn: Connection,
        timeout_secs: u64,
        proxy_log_timeout_secs: u64,
        workers: usize,
        query_timeout: Duration,
    ) -> Self {
        Self::with_capacity(
            conn,
            timeout_secs,
            proxy_log_timeout_secs,
            workers,
            query_timeout,
            QUEUE_CAPACITY,
        )
    }

    /// [`Self::new`] with the queue depth supplied.
    ///
    /// Only tests vary it. A capacity of 0 accepts a request solely when a
    /// worker is already waiting for one, so once the workers are gone every
    /// send is refused - which is the only way to reach the give-up path in
    /// `send_shutdown`.
    fn with_capacity(
        conn: Connection,
        timeout_secs: u64,
        proxy_log_timeout_secs: u64,
        workers: usize,
        query_timeout: Duration,
        capacity: usize,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<QueuedRequest>(capacity);
        let rx = Arc::new(Mutex::new(rx));
        let workers = workers.clamp(1, MAX_ANALYTICS_WORKERS);

        // One DuckDB connection per worker. Cloning can only fail on resource
        // exhaustion; degrade to fewer workers rather than refusing to start.
        let mut connections = Vec::with_capacity(workers);
        for _ in 1..workers {
            match conn.try_clone() {
                Ok(clone) => connections.push(clone),
                Err(e) => {
                    warn!(
                        "[analytics] connection clone failed, degrading to {} worker(s): {e}",
                        connections.len() + 1
                    );
                    break;
                }
            }
        }
        connections.push(conn);

        let mut handles = Vec::with_capacity(connections.len());
        for worker_conn in connections {
            worker_conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
            let rx = Arc::clone(&rx);
            handles.push(std::thread::spawn(move || {
                worker_loop(worker_conn, rx, query_timeout);
            }));
        }

        Self {
            tx,
            rx,
            handles: Arc::new(Mutex::new(handles)),
            timeout: Duration::from_secs(timeout_secs),
            proxy_log_timeout: Duration::from_secs(proxy_log_timeout_secs),
        }
    }
}

/// Pull requests from the shared queue until a Shutdown arrives or the
/// channel closes.
///
/// The queue guard is held across `recv()`, so only one worker waits at a
/// time; the rest park on the mutex until it is free. It is released before
/// the query runs, which is what lets another worker pick up the next request
/// while this one is still scanning. The wait being exclusive costs nothing
/// here - `recv()` returns as soon as a request lands - but it does mean the
/// mutex serialises the hand-off rather than the queue doing it.
fn worker_loop(
    conn: Connection,
    rx: Arc<Mutex<mpsc::Receiver<QueuedRequest>>>,
    query_timeout: Duration,
) {
    // Bounds a single operation so this thread can always be joined. `conn`
    // itself is not Sync, hence the interrupt handle.
    let watchdog = (query_timeout > Duration::ZERO).then(|| {
        let interrupt = conn.interrupt_handle();
        QueryWatchdog::spawn(interrupt, "analytics", query_timeout)
    });

    loop {
        let req = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.recv()
        };
        let queued = match req {
            Ok(queued) => queued,
            Err(_) => break,
        };
        // The caller's timeout only abandoned the wait - the request stayed
        // queued. Running it now would spend a whole scan on a result with no
        // reader left, which under load is what turns a queue into a backlog.
        // `Shutdown` carries no deadline and is always observed.
        if queued
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            debug!("[analytics] dropping a request whose caller timed out");
            continue;
        }
        let deadline = queued.deadline;
        match queued.kind {
            AnalyticsRequest::Requests {
                start_ts,
                end_ts,
                resp,
            } => run_query(&watchdog, deadline, resp, "requests", || {
                requests_impl(&conn, start_ts, end_ts)
            }),
            AnalyticsRequest::Tokens {
                start_ts,
                end_ts,
                resp,
            } => run_query(&watchdog, deadline, resp, "tokens", || {
                tokens_impl(&conn, start_ts, end_ts)
            }),
            AnalyticsRequest::ModelDist {
                start_ts,
                end_ts,
                resp,
            } => run_query(&watchdog, deadline, resp, "model_dist", || {
                model_dist_impl(&conn, start_ts, end_ts)
            }),
            AnalyticsRequest::TokenDist {
                start_ts,
                end_ts,
                resp,
            } => run_query(&watchdog, deadline, resp, "token_dist", || {
                token_dist_impl(&conn, start_ts, end_ts)
            }),
            AnalyticsRequest::QueryProxyLogs { params, resp } => {
                run_query(&watchdog, deadline, resp, "query_proxy_logs", || {
                    query_proxy_logs_impl(&conn, *params)
                })
            }
            AnalyticsRequest::Overview {
                start_ts,
                end_ts,
                resp,
            } => run_query(&watchdog, deadline, resp, "overview", || {
                overview_impl(&conn, start_ts, end_ts)
            }),
            AnalyticsRequest::Shutdown => {
                if let Some(watchdog) = &watchdog {
                    watchdog.run(|| {
                        let _ = conn.execute_batch("CHECKPOINT");
                    });
                } else {
                    let _ = conn.execute_batch("CHECKPOINT");
                }
                break;
            }
        }
    }

    if let Some(watchdog) = watchdog {
        watchdog.stop();
    }
}

impl Analytics {
    analytics_method!(requests, Requests, Vec<BucketEntry>);
    analytics_method!(tokens, Tokens, Vec<BucketEntry>);
    analytics_method!(model_dist, ModelDist, Vec<ModelDistEntry>);
    analytics_method!(token_dist, TokenDist, Vec<TokenDistEntry>);

    /// All overview aggregates in one worker round trip. Individual queries
    /// still run sequentially inside the worker, but the caller pays one
    /// channel hop and one HTTP request instead of six.
    pub async fn overview(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<OverviewMetrics, AnalyticsError> {
        let (resp, rx) = oneshot::channel();
        let deadline = Instant::now() + self.timeout;
        if let Err(e) = self.tx.try_send(QueuedRequest {
            deadline: Some(deadline),
            kind: AnalyticsRequest::Overview {
                start_ts,
                end_ts,
                resp,
            },
        }) {
            return Err(queue_send_error(e));
        }
        match timeout(self.timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                warn!("[analytics] overview oneshot cancelled");
                Err(AnalyticsError::Unavailable)
            }
            Err(_) => {
                warn!("[analytics] overview timed out");
                Err(AnalyticsError::Timeout)
            }
        }
    }

    pub async fn query_proxy_logs(
        &self,
        params: ProxyLogQueryParams,
    ) -> Result<ProxyLogQueryResult, AnalyticsError> {
        let (resp, rx) = oneshot::channel();
        let deadline = Instant::now() + self.proxy_log_timeout;
        if let Err(e) = self.tx.try_send(QueuedRequest {
            deadline: Some(deadline),
            kind: AnalyticsRequest::QueryProxyLogs {
                params: Box::new(params),
                resp,
            },
        }) {
            return Err(queue_send_error(e));
        }
        match timeout(self.proxy_log_timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                warn!("[analytics] query_proxy_logs oneshot cancelled");
                Err(AnalyticsError::Unavailable)
            }
            Err(_) => {
                warn!("[analytics] query_proxy_logs timed out");
                Err(AnalyticsError::Timeout)
            }
        }
    }

    pub fn shutdown(&self) {
        // One Shutdown per worker: each worker drains queued requests until it
        // consumes one, so every thread exits exactly once.
        //
        // A poisoned lock is recovered rather than skipped: counting zero
        // workers would send no Shutdown at all, and the joins below would
        // then leave every worker running.
        //
        // Not atomic with the drain below: a concurrent caller could empty
        // `handles` in between, leaving signals queued for handles this call
        // no longer owns. There is a single caller, so it is documented
        // rather than paid for with a lock held across the sends.
        let worker_count = self.handles.lock().unwrap_or_else(|e| e.into_inner()).len();

        // One budget for the whole teardown, not one per worker: this runs on
        // the forced-exit path immediately before `std::process::exit`, so
        // what matters is the total. It is split rather than shared - a queue
        // that stays full would otherwise spend all of it on sending, and
        // every worker would be detached before reaching its CHECKPOINT.
        let start = Instant::now();
        let total = Duration::from_secs(5);
        let send_deadline = start + total / 2;
        for _ in 0..worker_count {
            self.send_shutdown(send_deadline);
        }

        let join_deadline = start + total;
        let mut guard = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        for handle in guard.drain(..) {
            // Which worker consumes a Shutdown is decided by the queue, not
            // by this list's order, so a count of delivered signals cannot be
            // mapped back onto a handle - and `join` has no timeout of its
            // own. Ask the handle instead, and leave the rest to the exiting
            // process.
            while !handle.is_finished() && Instant::now() < join_deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }

    /// Hand one worker a Shutdown, giving up rather than waiting forever.
    ///
    /// `Analytics` owns the receiving end, so the channel can never disconnect
    /// from that side - the `Disconnected` arm below is unreachable in
    /// practice and kept only so the match stays exhaustive. A blocking `send`
    /// would wait forever should the workers be gone with the queue full, so
    /// the attempt is bounded by `deadline` and simply given up on.
    fn send_shutdown(&self, deadline: Instant) {
        loop {
            match self.tx.try_send(QueuedRequest {
                deadline: None,
                kind: AnalyticsRequest::Shutdown,
            }) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => return,
                Err(mpsc::TrySendError::Full(_)) if Instant::now() < deadline => {
                    // Shed the backlog and look again: it is requests that
                    // fill the queue, and dropping them frees a slot. Their
                    // callers have either timed out already or get
                    // `Unavailable` when the response sender goes with them.
                    //
                    // `try_lock`, not `lock`: a worker parked in `recv` holds
                    // this lock, and blocking on it deadlocks, because the
                    // Shutdown that would wake that worker is what we are
                    // here to send. Failing to lock means it parked on an
                    // empty queue, so a slot may already be free - retry
                    // rather than assume either way.
                    if let Ok(guard) = self.rx.try_lock() {
                        while guard.try_recv().is_ok() {}
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    warn!("[analytics] shutdown not delivered; a worker is left running");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::LogManager;
    use crate::db::logger::create_schema;
    use chrono::{DateTime, Utc};
    use duckdb::params;

    fn setup() -> (tempfile::TempDir, Connection, Analytics) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("analytics.duckdb");
        let conn = Connection::open(&path).unwrap();
        create_schema(&conn).unwrap();
        let analytics = Analytics::new(conn.try_clone().unwrap(), 5, 5, 2, Duration::ZERO);
        (dir, conn, analytics)
    }

    #[test]
    fn worker_loop_drops_a_request_whose_caller_already_gave_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("w.duckdb")).unwrap();
        create_schema(&conn).unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        let rx = Arc::new(Mutex::new(rx));

        // Already expired when it is dequeued, then a Shutdown so the loop
        // ends instead of parking on an empty channel.
        let (resp, mut answer) = oneshot::channel();
        tx.send(QueuedRequest {
            deadline: Some(Instant::now() - Duration::from_secs(1)),
            kind: AnalyticsRequest::Overview {
                start_ts: 0,
                end_ts: 0,
                resp,
            },
        })
        .unwrap();
        tx.send(QueuedRequest {
            deadline: None,
            kind: AnalyticsRequest::Shutdown,
        })
        .unwrap();

        worker_loop(conn, rx, Duration::ZERO);

        // No result was ever sent and the sender left with the request: had it
        // been run, the worker would have answered.
        assert!(
            answer.try_recv().is_err(),
            "an expired request must be dropped rather than answered"
        );
    }

    #[tokio::test]
    async fn a_refused_request_is_reported_as_busy_and_503() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("analytics.duckdb")).unwrap();
        create_schema(&conn).unwrap();
        // Capacity 0 hands a request over only if a worker is already waiting
        // for one, so with the workers retired every hand-off is refused -
        // which is what a caller has to be able to tell from a dead service.
        let analytics = Analytics::with_capacity(conn, 5, 5, 1, Duration::ZERO, 0);
        analytics.shutdown();

        let error = analytics.requests(0, 0).await.unwrap_err();
        assert!(
            matches!(error, AnalyticsError::Busy),
            "a full queue must report Busy, got {error:?}"
        );

        let (status, body) = error.into_response();
        // Same status `acquire_gate` gives a saturated gate: one "retry later"
        // answer, and the `Retry-After` layer in `main` covers both.
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0.code, 503);
    }

    #[tokio::test]
    async fn an_error_response_carries_the_in_flight_request_id() {
        // The console correlates a 503 from /api/stats and
        // /api/data/proxy-log by this id, so it must survive being built
        // outside `error.rs`.
        let (status, body) = crate::error::REQUEST_ID
            .scope("req-7".to_string(), async {
                AnalyticsError::Busy.into_response()
            })
            .await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0.request_id.as_deref(), Some("req-7"));

        let json = serde_json::to_value(&body.0).unwrap();
        assert_eq!(json["request_id"], "req-7");
    }

    #[test]
    fn send_shutdown_gives_up_rather_than_blocking_for_ever() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("analytics.duckdb")).unwrap();
        create_schema(&conn).unwrap();
        // Capacity 0 hands a request over only if a worker is already waiting
        // for one, so with the workers retired every send is refused - the
        // case a blocking send would never come back from.
        let analytics = Analytics::with_capacity(conn, 5, 5, 1, Duration::ZERO, 0);
        analytics.shutdown();

        let start = Instant::now();
        analytics.send_shutdown(Instant::now() + Duration::from_millis(200));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "send_shutdown must give up instead of blocking on a full queue: {elapsed:?}"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_proxy(
        conn: &Connection,
        ts: i64,
        model: &str,
        status: &str,
        prompt: i64,
        completion: i64,
        cached: i64,
    ) {
        let naive = DateTime::from_timestamp(ts, 0).unwrap().naive_utc();
        conn.execute(
            "INSERT INTO proxy_log (timestamp, request_id, api_key_name, model_name,
             provider_name, prompt_tokens, completion_tokens, total_tokens, cached_tokens,
             latency_ms, status, endpoint, is_streaming, upstream_model, provider_type, client_ip)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                naive,
                "req-1",
                "test-key",
                model,
                "test-provider",
                prompt,
                completion,
                prompt + completion,
                cached,
                50,
                status,
                "/v1/chat/completions",
                false,
                model,
                "openai_compat",
                "127.0.0.1"
            ],
        )
        .unwrap();
    }

    fn hour_floor() -> i64 {
        Utc::now().timestamp() / 3600 * 3600
    }

    #[tokio::test]
    async fn saturating_workers_and_shutting_down_concurrently_completes() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = crate::test_utils::test_config_fast_logs(
            dir.path().join("t.db").to_str().unwrap(),
            dir.path().join("t.duckdb").to_str().unwrap(),
        );
        config.log.analytics_workers = 4;
        let manager = LogManager::new(&config.log).unwrap();

        // Keep every worker busy, then shut down underneath them. A worker
        // stuck in a query would make `join()` never return.
        let queries: Vec<_> = (0..16)
            .map(|_| {
                let m = manager.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        for _ in 0..20 {
                            let _ = m.overview(0, 4_000_000_000).await;
                        }
                    })
                })
            })
            .collect();

        let start = std::time::Instant::now();
        manager.shutdown();
        let elapsed = start.elapsed();
        for query in queries {
            let _ = query.join();
        }
        assert!(
            elapsed < Duration::from_secs(15),
            "shutdown waited {elapsed:?} on busy workers"
        );
    }

    #[test]
    fn concurrent_shutdown_calls_both_return() {
        // `shutdown` joins while holding the handles lock, so a second caller
        // parks on that lock. It must still come back rather than deadlocking.
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::test_utils::test_config_fast_logs(
            dir.path().join("t.db").to_str().unwrap(),
            dir.path().join("t.duckdb").to_str().unwrap(),
        );
        let manager = LogManager::new(&config.log).unwrap();

        let second = manager.clone();
        crate::test_utils::assert_no_deadlock(Duration::from_secs(15), move || {
            let other = std::thread::spawn(move || second.shutdown());
            manager.shutdown();
            other.join().expect("concurrent shutdown must not deadlock");
        });
    }

    #[tokio::test]
    async fn overview_totals_filter_by_range() {
        let (_dir, conn, analytics) = setup();
        insert_proxy(&conn, hour_floor() + 100, "gpt-4", "success", 10, 20, 5);
        insert_proxy(&conn, hour_floor() - 3000, "llama", "success", 30, 40, 0);

        let wide = analytics
            .overview(hour_floor() - 7200, hour_floor() + 7200)
            .await
            .unwrap();
        assert_eq!(wide.total_requests, 2);
        assert_eq!(wide.total_tokens, 100);

        // Narrow range excludes the second event.
        let narrow = analytics
            .overview(hour_floor() - 1800, hour_floor() + 1800)
            .await
            .unwrap();
        assert_eq!(narrow.total_requests, 1);
    }

    #[tokio::test]
    async fn empty_range_returns_zero() {
        let (_dir, _conn, analytics) = setup();
        let m = analytics.overview(0, 1).await.unwrap();
        assert_eq!(m.total_requests, 0);
        assert_eq!(m.total_tokens, 0);
        assert!(analytics.requests(0, 1).await.unwrap().is_empty());
        assert!(analytics.model_dist(0, 1).await.unwrap().is_empty());
        let dist = analytics.token_dist(0, 1).await.unwrap();
        assert!(dist.iter().all(|e| e.count == 0));
    }

    #[tokio::test]
    async fn failing_query_surfaces_error_instead_of_empty_result() {
        let (_dir, conn, analytics) = setup();
        insert_proxy(&conn, hour_floor() + 10, "gpt-4", "success", 1, 1, 0);
        // Take the table away so every query fails. Callers must see that
        // rather than a successful response full of zeros.
        conn.execute_batch("DROP TABLE proxy_log").unwrap();

        assert!(
            matches!(
                analytics.overview(0, hour_floor() + 3600).await,
                Err(AnalyticsError::Failed)
            ),
            "overview must report the failure"
        );
        assert!(
            matches!(
                analytics.requests(0, hour_floor() + 3600).await,
                Err(AnalyticsError::Failed)
            ),
            "requests must report the failure"
        );
        assert!(
            matches!(
                analytics
                    .query_proxy_logs(ProxyLogQueryParams::default())
                    .await,
                Err(AnalyticsError::Failed)
            ),
            "query_proxy_logs must report the failure"
        );
    }

    #[tokio::test]
    async fn requests_buckets_by_hour() {
        let (_dir, conn, analytics) = setup();
        let h = hour_floor();
        insert_proxy(&conn, h + 120, "gpt-4", "success", 1, 1, 0);
        insert_proxy(&conn, h + 1800, "llama", "success", 1, 1, 0);
        insert_proxy(&conn, h - 3600 + 900, "gpt-4", "success", 1, 1, 0);

        let buckets = analytics.requests(h - 7200, h + 7200).await.unwrap();
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].timestamp, h - 3600);
        assert_eq!(buckets[0].count, 1);
        assert_eq!(buckets[1].timestamp, h);
        assert_eq!(buckets[1].count, 2);

        let tokens = analytics.tokens(h - 7200, h + 7200).await.unwrap();
        assert_eq!(tokens[1].count, 4);
    }

    #[tokio::test]
    async fn model_dist_groups_and_orders_desc() {
        let (_dir, conn, analytics) = setup();
        let h = hour_floor();
        insert_proxy(&conn, h + 10, "gpt-4", "success", 1, 1, 0);
        insert_proxy(&conn, h + 20, "gpt-4", "success", 1, 1, 0);
        insert_proxy(&conn, h + 30, "llama", "success", 1, 1, 0);

        let dist = analytics.model_dist(h - 3600, h + 3600).await.unwrap();
        assert_eq!(dist.len(), 2);
        assert_eq!(dist[0].model, "gpt-4");
        assert_eq!(dist[0].count, 2);
        assert_eq!(dist[1].model, "llama");
        assert_eq!(dist[1].count, 1);
    }

    #[tokio::test]
    async fn token_dist_splits_categories() {
        let (_dir, conn, analytics) = setup();
        let h = hour_floor();
        insert_proxy(&conn, h + 10, "gpt-4", "success", 100, 30, 20);

        let dist = analytics.token_dist(h - 3600, h + 3600).await.unwrap();
        let get = |cat: &str| {
            dist.iter()
                .find(|e| e.category == cat)
                .map(|e| e.count)
                .unwrap_or(0)
        };
        assert_eq!(get("uncached_input"), 80);
        assert_eq!(get("cached_input"), 20);
        assert_eq!(get("output"), 30);

        // cached > prompt is clamped to prompt. Aggregation sums columns
        // first, then splits: prompt=150, completion=35, cached=120.
        insert_proxy(&conn, h + 20, "llama", "success", 50, 5, 100);
        let dist = analytics.token_dist(h - 3600, h + 3600).await.unwrap();
        let get = |cat: &str| {
            dist.iter()
                .find(|e| e.category == cat)
                .map(|e| e.count)
                .unwrap_or(0)
        };
        assert_eq!(get("uncached_input"), 30);
        assert_eq!(get("cached_input"), 120);
        assert_eq!(get("output"), 35);
    }

    #[tokio::test]
    async fn overview_returns_all_aggregates() {
        let (_dir, conn, analytics) = setup();
        let h = hour_floor();
        insert_proxy(&conn, h + 10, "gpt-4", "success", 100, 30, 20);
        insert_proxy(&conn, h + 20, "llama", "success", 10, 5, 0);

        let m = analytics.overview(h - 3600, h + 3600).await.unwrap();
        assert_eq!(m.total_requests, 2);
        assert_eq!(m.total_tokens, 145);
        assert_eq!(m.request_buckets.len(), 1);
        assert_eq!(m.request_buckets[0].count, 2);
        assert_eq!(m.token_buckets.len(), 1);
        assert_eq!(m.token_buckets[0].count, 145);
        assert_eq!(m.model_dist.len(), 2);
        let get = |cat: &str| {
            m.token_dist
                .iter()
                .find(|e| e.category == cat)
                .map(|e| e.count)
                .unwrap_or(0)
        };
        assert_eq!(get("uncached_input"), 90);
        assert_eq!(get("cached_input"), 20);
        assert_eq!(get("output"), 35);
    }

    #[tokio::test]
    async fn query_proxy_logs_filters_and_paginates() {
        let (_dir, conn, analytics) = setup();
        let h = hour_floor();
        for i in 0..5 {
            let (model, status) = if i % 2 == 0 {
                ("gpt-4", "success")
            } else {
                ("llama", "error")
            };
            insert_proxy(&conn, h + i * 60, model, status, 10, 10, 0);
        }

        let params = ProxyLogQueryParams {
            page: 1,
            per_page: 10,
            start_ts: Some(h - 3600),
            end_ts: Some(h + 3600),
            model_name: Some("gpt-4".to_string()),
            ..Default::default()
        };
        let result = analytics.query_proxy_logs(params).await.unwrap();
        assert_eq!(result.total, 3);
        assert_eq!(result.items.len(), 3);
        assert!(result.items.iter().all(|e| e.model_name == "gpt-4"));

        // Pagination: page 2 of 2 rows per page (5 rows total).
        let params = ProxyLogQueryParams {
            page: 2,
            per_page: 2,
            start_ts: Some(h - 3600),
            end_ts: Some(h + 3600),
            ..Default::default()
        };
        let result = analytics.query_proxy_logs(params).await.unwrap();
        assert_eq!(result.total, 5);
        assert_eq!(result.items.len(), 2);
        // Ordered by timestamp DESC: items are at h+240, h+180.
        assert!(result.items[0].timestamp > result.items[1].timestamp);

        // Combined filters.
        let params = ProxyLogQueryParams {
            page: 1,
            per_page: 10,
            start_ts: Some(h - 3600),
            end_ts: Some(h + 3600),
            model_name: Some("llama".to_string()),
            status: Some("error".to_string()),
            ..Default::default()
        };
        let result = analytics.query_proxy_logs(params).await.unwrap();
        assert_eq!(result.total, 2);
    }
}
