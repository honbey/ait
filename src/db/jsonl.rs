use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use super::models::{LogEvent, send_shutdown};

/// Target every JSON line is emitted under.
///
/// A target of its own is what lets the line be selected from the rest of the
/// log, and what lets the filter in `main` keep it regardless of the level the
/// operator picked for diagnostics: these lines are a mirror of the request
/// log, not diagnostics, so `log.level = "warn"` should not quietly turn them
/// off.
pub const JSONL_TARGET: &str = "ait::jsonl";

/// Bounded, so a stall in consuming them drops events instead of growing the
/// queue without limit.
const JSONL_CHANNEL_CAP: usize = 4096;

/// Mirror of the request log as JSON lines on the tracing output.
///
/// The worker is the whole point of the indirection: `log_proxy` is called
/// from the request path, and writing a line means waiting on the tracing
/// writer. Handing the event to a channel keeps that off the request, at the
/// cost of dropping events under sustained bursts - the DuckDB copy is the
/// record, this is a mirror, so a drop loses a convenience and not data.
/// How often the mirror is allowed to say it dropped something.
const DROP_WARN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct JsonlSink {
    sender: mpsc::SyncSender<LogEvent>,
    /// Events handed over but never written, since the last warning.
    dropped: Arc<AtomicU64>,
    /// When the last warning was written; also the throttle.
    last_drop_warn: Arc<Mutex<Instant>>,
    /// Events the worker has written. The only handle a test has on whether
    /// the mirror is flowing: it reaches the log through the tracing writer,
    /// which a test cannot observe from another thread.
    emitted: Arc<AtomicU64>,
    worker_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl JsonlSink {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::sync_channel(JSONL_CHANNEL_CAP);
        let emitted = Arc::new(AtomicU64::new(0));
        let worker_emitted = Arc::clone(&emitted);
        let handle = thread::spawn(move || jsonl_worker(receiver, worker_emitted));

        Self {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
            last_drop_warn: Arc::new(Mutex::new(Instant::now())),
            emitted,
            worker_handle: Arc::new(Mutex::new(Some(handle))),
        }
    }

    pub fn send(&self, event: LogEvent) {
        if self.sender.try_send(event).is_err() {
            // Counted here, not reported: see `report_drops` for why one
            // warning per dropped event makes the congestion worse.
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.report_drops(false);
        }
    }

    pub fn shutdown(&self) {
        let signaled = send_shutdown(&self.sender, "jsonl");
        // Only join when the worker actually received the signal; joining one
        // that never did would hang.
        if signaled
            && let Ok(mut guard) = self.worker_handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
        // Whatever is still counted would otherwise never be mentioned: the
        // next warning is a second away, but there is no next one.
        self.report_drops(true);
        // Also the only place the mirror says what it did, which is how a
        // mirror that was never fed gets noticed.
        info!("[jsonl] mirrored {} events", self.emitted());
    }

    /// Warn at most once per [`DROP_WARN_INTERVAL`], carrying how many events
    /// were lost in between.
    ///
    /// Throttled because the consumer here is the tracing writer, far slower
    /// than the DuckDB appender the other mirror feeds: a warning per drop is
    /// written to the same stdout the worker is already struggling to write
    /// to, from the request thread rather than the worker, so drops would
    /// cause the drops. `force` is the shutdown path.
    fn report_drops(&self, force: bool) {
        let Ok(mut last) = self.last_drop_warn.lock() else {
            return;
        };
        if !force && last.elapsed() < DROP_WARN_INTERVAL {
            return;
        }
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            warn!("[jsonl] {dropped} events dropped, mirror buffer full");
        }
        *last = Instant::now();
    }

    /// How many events the worker has written.
    pub fn emitted(&self) -> u64 {
        self.emitted.load(Ordering::Relaxed)
    }
}

impl Default for JsonlSink {
    fn default() -> Self {
        Self::new()
    }
}

fn jsonl_worker(receiver: mpsc::Receiver<LogEvent>, emitted: Arc<AtomicU64>) {
    while let Ok(event) = receiver.recv() {
        match event {
            LogEvent::Shutdown => break,
            other => emit(other, &emitted),
        }
    }
    // Drain what was accepted before the signal: the events are already in the
    // channel and cost one write each, so there is no reason to drop them.
    while let Ok(event) = receiver.try_recv() {
        if !matches!(event, LogEvent::Shutdown) {
            emit(event, &emitted);
        }
    }
}

fn emit(event: LogEvent, emitted: &AtomicU64) {
    let line = event_to_line(&event);
    if line.is_empty() {
        return;
    }
    info!(target: JSONL_TARGET, "{}", line);
    emitted.fetch_add(1, Ordering::Relaxed);
}

/// Serialize an event as one JSON object, with no newlines inside it - that is
/// what makes a sequence of them a JSONL stream. An event that cannot be
/// serialized is skipped rather than written as a broken line.
fn event_to_line(event: &LogEvent) -> String {
    let line = match event {
        LogEvent::Access(e) => serde_json::to_string(e),
        LogEvent::Proxy(e) => serde_json::to_string(e.as_ref()),
        LogEvent::Audit(e) => serde_json::to_string(e),
        LogEvent::Shutdown => return String::new(),
    };
    match line {
        // Unreachable in practice - `to_string` escapes a newline rather than
        // emitting one - but silent here and noisy below would be the wrong
        // way round for two arms that mean the same thing.
        Ok(line) if !line.contains('\n') => line,
        Ok(line) => {
            warn!("[jsonl] event dropped, line would not be valid JSONL: {line}");
            String::new()
        }
        Err(e) => {
            warn!("[jsonl] event dropped, could not serialize: {e}");
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{AccessEvent, AuditEvent};
    use crate::test_utils::make_proxy_event;

    #[test]
    fn each_event_is_one_line_with_no_embedded_newline() {
        let event = LogEvent::Proxy(Box::new(make_proxy_event("m1", "200", 0)));
        let line = event_to_line(&event);
        assert!(!line.is_empty());
        assert!(
            !line.contains('\n'),
            "a JSONL line cannot contain a newline"
        );
        let value: serde_json::Value =
            serde_json::from_str(&line).expect("the line must parse as JSON");
        assert_eq!(value["model_name"], "m1");
    }

    #[test]
    fn access_and_audit_events_are_lines_too() {
        let access = LogEvent::Access(AccessEvent {
            timestamp: chrono::Utc::now(),
            method: "GET".to_string(),
            path: "/api/models".to_string(),
            status: 200,
            latency_ms: 3,
            client_ip: Some("127.0.0.1".to_string()),
            request_id: "req-1".to_string(),
        });
        let audit = LogEvent::Audit(AuditEvent {
            timestamp: chrono::Utc::now(),
            request_id: "req-2".to_string(),
            action: "create".to_string(),
            resource: "provider".to_string(),
            resource_id: "p1".to_string(),
            detail: None,
        });
        for event in [access, audit] {
            let line = event_to_line(&event);
            assert!(
                serde_json::from_str::<serde_json::Value>(&line).is_ok(),
                "{line} must parse as JSON"
            );
        }
    }

    #[test]
    fn the_shutdown_signal_is_not_a_line() {
        assert_eq!(event_to_line(&LogEvent::Shutdown), "");
    }

    /// Collects the formatted output of a block, so the assertion can be about
    /// what actually reaches the log rather than about the serializer.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The point of the sink is what comes out the other end: one line per
    /// event, carrying the target a collector can select on, and parseable on
    /// its own. Asserted through the real subscriber because the level and the
    /// target are exactly what a filter is able to drop.
    #[test]
    fn an_event_reaches_the_tracing_output_as_one_parseable_line() {
        let sink = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .without_time()
            .finish();

        let line = tracing::subscriber::with_default(subscriber, || {
            emit(
                LogEvent::Proxy(Box::new(make_proxy_event("m1", "200", 0))),
                &AtomicU64::new(0),
            );
            String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
        });

        assert!(
            line.contains(JSONL_TARGET),
            "target must be selectable: {line}"
        );
        let json = line
            .lines()
            .find(|l| l.contains("\"model_name\""))
            .unwrap_or(&line);
        let start = json.find('{').expect("the line must carry a JSON object");
        let value: serde_json::Value =
            serde_json::from_str(&json[start..]).expect("the payload must parse");
        assert_eq!(value["model_name"], "m1");
    }
}
