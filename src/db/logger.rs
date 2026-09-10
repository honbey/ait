use duckdb::{Connection, Result};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{error, info, warn};

use super::analytics::{Analytics, AnalyticsError};
use super::jsonl::JsonlSink;
use super::models::{
    AccessEvent, AuditEvent, BucketEntry, LogEvent, ModelDistEntry, OverviewMetrics, ProxyEvent,
    ProxyLogQueryParams, ProxyLogQueryResult, TokenDistEntry, send_shutdown,
};
use super::watchdog::QueryWatchdog;

mod writes;

use writes::{flush_buffer, flush_events};
#[derive(Clone)]
pub struct LogManager {
    sender: mpsc::SyncSender<LogEvent>,
    analytics: Analytics,
    worker_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    jsonl: Option<JsonlSink>,
}

/// Pin DuckDB's memory ceiling and thread count.
///
/// Left alone, DuckDB sizes itself from the memory and CPU it can see, which
/// inside a container is the host rather than the cgroup limit: a single wide
/// aggregate over a long retention window can then grow past what the
/// container is allowed and take the proxy down with it.
///
/// Both settings are database-scoped, so applying them once here covers the
/// log worker and every analytics connection cloned from it. Verified: clones
/// inherit the values, while a connection opened from scratch against the same
/// file does not - only `LogManager` opens this database.
fn apply_duckdb_limits(conn: &Connection, config: &crate::config::LogConfig) -> Result<()> {
    conn.execute_batch(&format!(
        "SET memory_limit = '{} MiB'; SET threads = {};",
        config.duckdb_memory_limit_mb, config.duckdb_threads
    ))
}

/// Create the log tables and indexes if they do not exist yet.
pub(crate) fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS access_log (
            timestamp  TIMESTAMP NOT NULL,
            request_id VARCHAR NOT NULL,
            method     VARCHAR NOT NULL,
            path       VARCHAR NOT NULL,
            status     INT NOT NULL,
            latency_ms BIGINT NOT NULL,
            client_ip  VARCHAR
        );
        CREATE TABLE IF NOT EXISTS proxy_log (
            timestamp         TIMESTAMP NOT NULL,
            request_id        VARCHAR NOT NULL,
            api_key_name      VARCHAR,
            model_name        VARCHAR NOT NULL,
            provider_name     VARCHAR NOT NULL,
            prompt_tokens     BIGINT,
            completion_tokens BIGINT,
            total_tokens      BIGINT,
            cached_tokens     BIGINT,
            latency_ms        BIGINT NOT NULL,
            status                 VARCHAR NOT NULL,
            endpoint               VARCHAR NOT NULL DEFAULT '',
            is_streaming           BOOLEAN NOT NULL DEFAULT false,
            time_to_first_token_ms BIGINT,
            upstream_model         VARCHAR NOT NULL DEFAULT '',
            provider_type          VARCHAR NOT NULL DEFAULT '',
            response_body_size     BIGINT,
            error_message          VARCHAR,
            client_ip              VARCHAR,
            upstream_request_id    VARCHAR
        );
        CREATE TABLE IF NOT EXISTS audit_log (
            timestamp   TIMESTAMP NOT NULL,
            request_id  VARCHAR NOT NULL,
            action      VARCHAR NOT NULL,
            resource    VARCHAR NOT NULL,
            resource_id VARCHAR NOT NULL,
            detail      VARCHAR
        );
        CREATE INDEX IF NOT EXISTS idx_access_log_timestamp ON access_log(timestamp);
        CREATE INDEX IF NOT EXISTS idx_proxy_log_timestamp ON proxy_log(timestamp);
        CREATE INDEX IF NOT EXISTS idx_audit_log_timestamp ON audit_log(timestamp);",
    )?;
    // The column is appended, not inserted, for files that predate it - which
    // is where the appender binds it, so both layouts stay aligned.
    conn.execute_batch(
        "ALTER TABLE proxy_log ADD COLUMN IF NOT EXISTS upstream_request_id VARCHAR;",
    )
}

impl LogManager {
    pub fn new(config: &crate::config::LogConfig) -> Result<Self> {
        let conn = Connection::open(&config.path)?;
        apply_duckdb_limits(&conn, config)?;
        create_schema(&conn)?;

        let flush_interval = Duration::from_secs(config.flush_interval_secs);
        let flush_batch = config.flush_batch;
        let retention_every = config.retention_every;
        let retention_days = config.retention_days;
        let (sender, receiver) = mpsc::sync_channel(config.channel_cap as usize);
        let query_timeout = Duration::from_secs(config.duckdb_query_timeout_secs);
        let analytics = Analytics::new(
            conn.try_clone()?,
            config.analytics_timeout_secs,
            config.proxy_log_timeout_secs,
            config.analytics_workers,
            query_timeout,
        );

        let worker_conn = conn.try_clone()?;
        let handle = thread::spawn(move || {
            if let Err(e) = worker_loop(
                receiver,
                worker_conn,
                flush_batch,
                flush_interval,
                retention_every,
                retention_days,
                query_timeout,
            ) {
                error!("[logs] worker exited with error: {e}");
            }
        });

        // Nothing can fail at startup any more: there is no endpoint to reach
        // and no credential to check, so an enabled sink is always enabled.
        let jsonl = if config.jsonl.enabled {
            info!("[jsonl] request log mirrored to the tracing output");
            Some(JsonlSink::new())
        } else {
            None
        };

        Ok(Self {
            sender,
            analytics,
            worker_handle: Arc::new(Mutex::new(Some(handle))),
            jsonl,
        })
    }

    pub fn log_access(&self, event: AccessEvent) {
        if let Some(jsonl) = &self.jsonl {
            jsonl.send(LogEvent::Access(event.clone()));
        }
        if let Err(e) = self.sender.try_send(LogEvent::Access(event)) {
            warn!("[logs] access buffer full, dropping event: {e}");
        }
    }

    pub fn log_proxy(&self, event: ProxyEvent) {
        if let Some(jsonl) = &self.jsonl {
            jsonl.send(LogEvent::Proxy(Box::new(event.clone())));
        }
        if let Err(e) = self.sender.try_send(LogEvent::Proxy(Box::new(event))) {
            warn!("[logs] proxy buffer full, dropping event: {e}");
        }
    }

    /// Audit events share the bounded channel with proxy and access events, so
    /// a sustained burst can drop one rather than block the caller or let the
    /// buffer grow without bound. DuckDB ingests rows far faster than the
    /// proxy emits them (hundreds of thousands per second), which keeps the
    /// buffer from filling in practice.
    pub fn log_audit(&self, event: AuditEvent) {
        if let Some(jsonl) = &self.jsonl {
            jsonl.send(LogEvent::Audit(event.clone()));
        }
        if let Err(e) = self.sender.try_send(LogEvent::Audit(event)) {
            warn!("[logs] audit buffer full, dropping event: {e}");
        }
    }

    pub async fn requests(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<BucketEntry>, AnalyticsError> {
        self.analytics.requests(start_ts, end_ts).await
    }

    pub async fn tokens(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<BucketEntry>, AnalyticsError> {
        self.analytics.tokens(start_ts, end_ts).await
    }

    pub async fn model_dist(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<ModelDistEntry>, AnalyticsError> {
        self.analytics.model_dist(start_ts, end_ts).await
    }

    pub async fn token_dist(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<TokenDistEntry>, AnalyticsError> {
        self.analytics.token_dist(start_ts, end_ts).await
    }

    pub async fn overview(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<OverviewMetrics, AnalyticsError> {
        self.analytics.overview(start_ts, end_ts).await
    }

    pub async fn query_proxy_logs(
        &self,
        params: ProxyLogQueryParams,
    ) -> Result<ProxyLogQueryResult, AnalyticsError> {
        self.analytics.query_proxy_logs(params).await
    }

    /// How many events the JSONL mirror has written. Exists for tests: the
    /// mirror reaches the log through the tracing writer, which a test on
    /// another thread cannot observe.
    #[cfg(test)]
    pub(crate) fn jsonl_emitted(&self) -> u64 {
        self.jsonl.as_ref().map(JsonlSink::emitted).unwrap_or(0)
    }

    pub fn shutdown(&self) {
        let signaled = send_shutdown(&self.sender, "logs");

        // Joining a worker that never received the signal would hang, so only
        // wait when the shutdown was actually delivered.
        if signaled
            && let Ok(mut guard) = self.worker_handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
        if let Some(jsonl) = &self.jsonl {
            jsonl.shutdown();
        }
        self.analytics.shutdown();
    }
}

fn worker_loop(
    receiver: mpsc::Receiver<LogEvent>,
    conn: Connection,
    flush_batch: u64,
    flush_interval: Duration,
    retention_every: u64,
    retention_days: u64,
    query_timeout: Duration,
) -> Result<()> {
    // Same backstop as the analytics workers: a flush or a retention DELETE
    // that runs forever would keep this thread unjoinable.
    let watchdog = (query_timeout > Duration::ZERO).then(|| {
        let interrupt = conn.interrupt_handle();
        QueryWatchdog::spawn(interrupt, "logs", query_timeout)
    });
    let mut buffer: Vec<LogEvent> = Vec::with_capacity(flush_batch as usize);
    let mut flush_count = 0u64;

    loop {
        let mut shutdown = false;

        match receiver.recv_timeout(flush_interval) {
            Ok(LogEvent::Shutdown) => shutdown = true,
            Ok(event) => buffer.push(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !buffer.is_empty() {
                    flush(
                        &watchdog,
                        &conn,
                        &mut buffer,
                        &mut flush_count,
                        retention_every,
                        retention_days,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !buffer.is_empty() {
                    run(&watchdog, || {
                        let _ = flush_events(&conn, &buffer);
                    });
                }
                run(&watchdog, || {
                    let _ = conn.execute_batch("CHECKPOINT");
                });
                if let Some(watchdog) = watchdog {
                    watchdog.stop();
                }
                return Ok(());
            }
        }

        // Drain at most one batch. Under sustained load the channel can hold
        // far more than that (up to `log.channel_cap`), and taking all of it
        // would grow the buffer to the channel's capacity before a single row
        // was written.
        while (buffer.len() as u64) < flush_batch {
            match receiver.try_recv() {
                Ok(LogEvent::Shutdown) => shutdown = true,
                Ok(other) => buffer.push(other),
                Err(_) => break,
            }
        }

        if (buffer.len() as u64) >= flush_batch {
            flush(
                &watchdog,
                &conn,
                &mut buffer,
                &mut flush_count,
                retention_every,
                retention_days,
            );
        }

        if shutdown {
            if !buffer.is_empty() {
                run(&watchdog, || {
                    let _ = flush_events(&conn, &buffer);
                });
            }
            run(&watchdog, || {
                let _ = conn.execute_batch("CHECKPOINT");
            });
            if let Some(watchdog) = watchdog {
                watchdog.stop();
            }
            return Ok(());
        }
    }
}

/// Run a DuckDB operation under the worker's deadline, if the watchdog is armed.
fn run<T>(watchdog: &Option<QueryWatchdog>, f: impl FnOnce() -> T) -> T {
    match watchdog {
        Some(watchdog) => watchdog.run(f),
        None => f(),
    }
}

fn flush(
    watchdog: &Option<QueryWatchdog>,
    conn: &Connection,
    buffer: &mut Vec<LogEvent>,
    flush_count: &mut u64,
    retention_every: u64,
    retention_days: u64,
) {
    run(watchdog, || {
        flush_buffer(conn, buffer, flush_count, retention_every, retention_days);
    });
}

#[cfg(test)]
mod tests {
    use super::writes::cleanup_expired;
    use super::*;

    // ── Throughput checks (manual: `cargo test -- --ignored --nocapture`) ──

    const PERF_ROWS: u64 = 200_000;

    /// Rows the manual throughput checks seed. Overridable so the query
    /// benchmark can be run in a debug build, where DuckDB is compiled without
    /// optimisations and 200k rows do not ingest inside the deadline:
    /// `AIT_PERF_ROWS=20000 cargo test --bin ait perf_proxy_log_query -- --ignored`.
    fn perf_rows() -> u64 {
        std::env::var("AIT_PERF_ROWS")
            .ok()
            .and_then(|rows| rows.parse().ok())
            .unwrap_or(PERF_ROWS)
    }

    /// Fill the log with `rows` proxy events and wait until the worker has
    /// flushed every one of them, so a query measures the full table.
    async fn seed_proxy_rows(log_manager: &LogManager, rows: u64) {
        let now = Utc::now().timestamp();
        let start = Instant::now();
        for i in 0..rows {
            log_manager.log_proxy(make_proxy_event(
                &format!("m{}", i % 50),
                if i % 7 == 0 { "error" } else { "success" },
                100,
            ));
        }
        let queued = start.elapsed();
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let overview = log_manager.overview(now - 3600, now + 3600).await.unwrap();
            if overview.total_requests >= rows {
                let elapsed = start.elapsed();
                println!(
                    "PERF ingest: {rows} rows queued in {queued:?}, durable in {elapsed:?} \
                     ({:.0} rows/s)",
                    rows as f64 / elapsed.as_secs_f64()
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "only {} of {rows} rows were flushed",
                overview.total_requests
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    #[ignore = "manual throughput check"]
    async fn perf_proxy_log_ingest() {
        let (log_manager, _dir) = temp_log_manager(1000, 1, 100_000, u64::MAX, 30);
        seed_proxy_rows(&log_manager, perf_rows()).await;
    }

    #[tokio::test]
    #[ignore = "manual throughput check"]
    async fn perf_proxy_log_query() {
        let (log_manager, _dir) = temp_log_manager(1000, 1, 100_000, u64::MAX, 30);
        seed_proxy_rows(&log_manager, perf_rows()).await;
        let now = Utc::now().timestamp();
        // Each case repeats: the first pass pays for statement preparation and
        // the optimiser's cold start, which is not what this measures. Page 199
        // lands near the end of the table, so it exercises the OFFSET walk that
        // `MAX_OFFSET_ROWS` bounds; page 1000 is past the end, where only the
        // count runs.
        for page in [1, 1, 1, 199, 199, 199, 1000, 1000, 1000] {
            let params = crate::db::models::ProxyLogQueryParams {
                page,
                per_page: 100,
                start_ts: Some(now - 3600),
                end_ts: Some(now + 3600),
                ..Default::default()
            };
            let start = Instant::now();
            let result = log_manager.query_proxy_logs(params).await.unwrap();
            println!(
                "PERF query at offset {}: total={} rows={} in {:?}",
                (page - 1) * 100,
                result.total,
                result.items.len(),
                start.elapsed()
            );
        }
    }

    #[test]
    fn duckdb_limits_reach_cloned_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limits.duckdb");
        let mut config = crate::test_utils::test_config_fast_logs(
            dir.path().join("t.db").to_str().unwrap(),
            path.to_str().unwrap(),
        )
        .log;
        config.duckdb_memory_limit_mb = 256;
        config.duckdb_threads = 3;

        let conn = Connection::open(path.to_str().unwrap()).unwrap();
        apply_duckdb_limits(&conn, &config).unwrap();

        // The log worker and the analytics workers are clones of this
        // connection, and clones share the database instance, so the ceiling
        // set once here covers all of them. (A connection opened separately
        // would instead fall back to the host's memory and core count.)
        let clone = conn.try_clone().unwrap();
        let memory: String = clone
            .query_row("SELECT current_setting('memory_limit')", [], |r| r.get(0))
            .unwrap();
        let threads: i64 = clone
            .query_row("SELECT current_setting('threads')", [], |r| r.get(0))
            .unwrap();
        assert!(memory.starts_with("256"), "memory_limit was {memory}");
        assert_eq!(threads, 3);
    }
    use crate::test_utils::{
        make_access_event, make_audit_event, make_proxy_event, test_config_fast_logs,
    };
    use chrono::Utc;
    use duckdb::params;
    use std::time::{Duration, Instant};

    fn temp_log_manager(
        flush_batch: u64,
        flush_interval_secs: u64,
        channel_cap: u64,
        retention_every: u64,
        retention_days: u64,
    ) -> (LogManager, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = test_config_fast_logs(
            dir.path().join("test.db").to_str().unwrap(),
            dir.path().join("logs.duckdb").to_str().unwrap(),
        );
        config.log.flush_batch = flush_batch;
        config.log.flush_interval_secs = flush_interval_secs;
        config.log.channel_cap = channel_cap;
        config.log.retention_every = retention_every;
        config.log.retention_days = retention_days;
        let manager = LogManager::new(&config.log).unwrap();
        (manager, dir)
    }

    #[tokio::test]
    async fn log_access_writes_row_with_fields() {
        let (manager, dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.log_access(make_access_event("/api/providers", 200));
        // shutdown joins the worker, so the flush is guaranteed complete.
        manager.shutdown();
        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let (method, path_col, status): (String, String, i32) = conn
            .query_row("SELECT method, path, status FROM access_log", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path_col, "/api/providers");
        assert_eq!(status, 200);
    }

    /// The wiring rather than the sink itself: the jsonl tests only ever call
    /// the sink directly, so deleting the three `jsonl.send(...)` calls above
    /// leaves them green. This is what stands behind those lines - and behind
    /// the gate in front of them.
    #[tokio::test]
    async fn an_enabled_mirror_receives_what_the_manager_logs() {
        let (state, _dir) = crate::test_utils::create_test_state();

        let mut config = state.config.log.clone();
        config.jsonl.enabled = true;
        let mirror = LogManager::new(&config).unwrap();
        mirror.log_proxy(make_proxy_event("m1", "200", 0));
        // shutdown drains the channel and joins the worker, so anything handed
        // over has been written by the time it returns.
        mirror.shutdown();
        assert!(mirror.jsonl_emitted() >= 1, "the mirror must see the event");

        let plain = LogManager::new(&state.config.log).unwrap();
        plain.log_proxy(make_proxy_event("m1", "200", 0));
        plain.shutdown();
        assert_eq!(
            plain.jsonl_emitted(),
            0,
            "a disabled mirror must not be handed anything"
        );
    }

    #[tokio::test]
    async fn log_proxy_writes_row_with_fields() {
        let (manager, dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.log_proxy(make_proxy_event("gpt-4", "success", 300));
        // shutdown joins the worker, so the flush is guaranteed complete.
        manager.shutdown();
        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let (model, status, total_tokens, is_streaming): (String, String, i64, bool) = conn
            .query_row(
                "SELECT model_name, status, total_tokens, is_streaming FROM proxy_log",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(model, "gpt-4");
        assert_eq!(status, "success");
        assert_eq!(total_tokens, 300);
        assert!(!is_streaming);
    }

    #[tokio::test]
    async fn log_audit_writes_row_with_fields() {
        let (manager, dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.log_audit(make_audit_event("delete"));
        // shutdown joins the worker, so the flush is guaranteed complete.
        manager.shutdown();
        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let (action, resource): (String, String) = conn
            .query_row("SELECT action, resource FROM audit_log", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(action, "delete");
        assert_eq!(resource, "api_key");
    }

    #[tokio::test]
    async fn query_returns_written_proxy_rows() {
        let (manager, _dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.log_proxy(make_proxy_event("gpt-4", "success", 300));
        let now = Utc::now().timestamp();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let count = manager
                .overview(now - 3600, now + 3600)
                .await
                .unwrap()
                .total_requests;
            if count >= 1 {
                break;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for proxy row via analytics query");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let dist = manager.model_dist(now - 3600, now + 3600).await.unwrap();
        assert_eq!(dist.len(), 1);
        assert_eq!(dist[0].model, "gpt-4");
        assert_eq!(dist[0].count, 1);
        manager.shutdown();
    }

    #[test]
    fn failed_flush_rolls_back_the_whole_batch() {
        // A failure part-way through a mixed batch must not leave the tables
        // that were already appended to; the batch is dropped as a unit.
        let dir = tempfile::TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        create_schema(&conn).unwrap();
        conn.execute_batch("DROP TABLE audit_log").unwrap();

        let events = vec![
            LogEvent::Access(make_access_event("/api/providers", 200)),
            LogEvent::Proxy(Box::new(make_proxy_event("gpt-4", "200", 100))),
            LogEvent::Audit(make_audit_event("create")),
        ];
        assert!(!flush_events(&conn, &events));

        let access: u64 = conn
            .query_row("SELECT COUNT(*) FROM access_log", [], |row| row.get(0))
            .unwrap();
        let proxy: u64 = conn
            .query_row("SELECT COUNT(*) FROM proxy_log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(access, 0, "access_log must be rolled back");
        assert_eq!(proxy, 0, "proxy_log must be rolled back");
    }

    #[test]
    fn flush_events_writes_nulls_and_timestamps() {
        // The Appender path still has to round-trip optional columns and
        // timestamps, which the per-row INSERT path used to bind directly.
        let (manager, dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.log_proxy(make_proxy_event("gpt-4", "200", 300));
        manager.shutdown();

        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let (ttft, error_message, timestamp): (Option<i64>, Option<String>, chrono::NaiveDateTime) =
            conn.query_row(
                "SELECT time_to_first_token_ms, error_message, timestamp FROM proxy_log",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(ttft, None);
        assert_eq!(error_message, None);
        // A timestamp stored as the epoch would mean the binding silently
        // dropped the value.
        assert!(
            timestamp
                > chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
        );
    }

    #[test]
    fn mixed_batch_writes_all_three_tables() {
        let (manager, dir) = temp_log_manager(100, 3600, 10000, u64::MAX, 30);
        manager.log_access(make_access_event("/api/providers", 200));
        manager.log_proxy(make_proxy_event("gpt-4", "200", 100));
        manager.log_audit(make_audit_event("create"));
        manager.shutdown();

        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let count = |table: &str| -> u64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(count("access_log"), 1);
        assert_eq!(count("proxy_log"), 1);
        assert_eq!(count("audit_log"), 1);
    }

    #[test]
    fn shutdown_flushes_pending_events() {
        let (manager, dir) = temp_log_manager(100, 3600, 10000, u64::MAX, 30);
        // Nothing flushes until shutdown: batch not full, interval not elapsed.
        for i in 0..3 {
            manager.log_proxy(make_proxy_event(&format!("m{i}"), "success", 10));
        }
        manager.shutdown();
        let path = dir.path().join("logs.duckdb");
        let conn = Connection::open(&path).unwrap();
        let count: u64 = conn
            .query_row("SELECT COUNT(*) FROM proxy_log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn shutdown_is_idempotent() {
        let (manager, _dir) = temp_log_manager(1, 1, 10000, u64::MAX, 30);
        manager.shutdown();
        manager.shutdown();
    }

    #[tokio::test]
    async fn retention_cleanup_deletes_old_rows_keeps_fresh() {
        let (manager, dir) = temp_log_manager(1, 1, 10000, 1, 0);
        let mut old = make_proxy_event("gpt-4", "success", 10);
        old.timestamp = Utc::now() - chrono::Duration::days(2);
        manager.log_proxy(old);
        // shutdown joins the worker, so the flush (and the retention cleanup
        // that follows every flush with retention_every=1) is guaranteed done.
        manager.shutdown();
        let conn = Connection::open(dir.path().join("logs.duckdb")).unwrap();
        let count = |conn: &Connection| -> u64 {
            conn.query_row("SELECT COUNT(*) FROM proxy_log", [], |row| row.get(0))
                .unwrap()
        };
        // The worker's retention cleanup removed the 2-day-old row.
        assert_eq!(count(&conn), 0);

        // The cleanup window logic itself: a fresh row survives a 30-day
        // retention window and is removed by a 0-day one.
        conn.execute(
            "INSERT INTO proxy_log
             (timestamp, request_id, model_name, provider_name, latency_ms, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                Utc::now().naive_utc(),
                "req-1",
                "gpt-4",
                "openai",
                10i64,
                "success",
            ],
        )
        .unwrap();
        cleanup_expired(&conn, 30);
        assert_eq!(count(&conn), 1);
        cleanup_expired(&conn, 0);
        assert_eq!(count(&conn), 0);
    }

    #[tokio::test]
    async fn full_channel_drops_events_without_panic() {
        let (manager, dir) = temp_log_manager(100, 3600, 1, u64::MAX, 30);
        // Let the worker park on recv_timeout, leaving the channel empty.
        std::thread::sleep(Duration::from_millis(100));
        for i in 0..5 {
            manager.log_proxy(make_proxy_event(&format!("m{i}"), "success", 10));
        }
        manager.shutdown();
        let path = dir.path().join("logs.duckdb");
        let conn = Connection::open(&path).unwrap();
        let count: u64 = conn
            .query_row("SELECT COUNT(*) FROM proxy_log", [], |row| row.get(0))
            .unwrap();
        // The channel holds at most 1 event. Whether the worker drains every
        // send or some sends hit a full channel and get dropped depends on
        // thread scheduling, so assert the invariants that actually matter:
        // shutdown flushes at least the buffered event without panicking,
        // and events are never duplicated.
        assert!(
            count >= 1,
            "shutdown must flush at least the buffered event"
        );
        assert!(count <= 5, "events must not be duplicated");
    }
}
