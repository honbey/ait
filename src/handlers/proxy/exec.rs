use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json,
    body::Body,
    http::{HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use reqwest::Request;
use tokio::time::sleep;
use tracing::{debug, trace, warn};

use crate::app::{AppState, collect_forwarded_headers};
use crate::config::ConfigApp;
use crate::db::ProxyEvent;
use crate::error::AitError;
use crate::providers::UpstreamProvider;

use super::guard::{ProxyLogGuard, UsageTokens, parse_upstream_request_id, parse_usage_value};
use super::sse::SseTransformStream;

/// Upper bound on the buffer pre-sized from `Content-Length`.
const MAX_BODY_HINT_BYTES: usize = 1024 * 1024;

/// Why a response body stopped being read.
///
/// The two are reported apart because collapsing them made a connection reset
/// read as "upstream response too large" in the request log - the one place an
/// operator looks when a call fails.
enum BodyReadError {
    /// The upstream broke off mid-body, so what arrived is incomplete.
    Transport,
    /// The body passed `proxy.max_response_body_bytes`.
    TooLarge,
}

fn body_read_error_response(error: BodyReadError) -> (axum::http::StatusCode, Json<AitError>) {
    match error {
        BodyReadError::Transport => {
            AitError::upstream_error(502, "upstream response interrupted").into_response()
        }
        BodyReadError::TooLarge => {
            AitError::upstream_error(502, "upstream response too large").into_response()
        }
    }
}

/// Characters of a diagnostic string kept at warn level.
///
/// Deployments run at info, so warn lines are what an operator reads, while
/// trace is off. Upstream error bodies and reqwest errors (which carry the
/// full URL) are truncated here and logged in full at trace instead.
const LOG_DETAIL_CHARS: usize = 512;

fn truncate_detail(text: &str) -> String {
    if text.len() <= LOG_DETAIL_CHARS {
        return text.to_string();
    }
    let end = text.floor_char_boundary(LOG_DETAIL_CHARS);
    format!("{}...", &text[..end])
}

/// The id the upstream reports for a call in its `x-request-id` response
/// header, which it sets even when the payload has no `id`.
fn upstream_request_id_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// `proxy.max_response_body_bytes` as a `usize`.
///
/// `0` disables the cap, following the convention the rest of the config uses:
/// `main` reads `max_request_body_bytes` the same way to decide whether to
/// install a `DefaultBodyLimit` at all.
fn max_response_body_bytes(config: &ConfigApp) -> usize {
    match config.proxy.max_response_body_bytes {
        0 => usize::MAX,
        bytes => bytes as usize,
    }
}

/// Read an upstream body into memory, refusing to grow past `max_body`.
///
/// Shared by both proxy paths: the non-streamed one returns the body to the
/// client, the streamed one only logs it, and both have to be bounded - an
/// upstream whose body never ends would otherwise be read in full.
async fn read_capped_body(
    response: reqwest::Response,
    max_body: usize,
) -> Result<Vec<u8>, BodyReadError> {
    // Pre-size from Content-Length so a sizable body does not walk the buffer
    // through repeated reallocations. The header is upstream-controlled, so it
    // is trusted only up to MAX_BODY_HINT_BYTES.
    let hint = response
        .content_length()
        .unwrap_or(0)
        .min(max_body.min(MAX_BODY_HINT_BYTES) as u64) as usize;
    let mut body = Vec::with_capacity(hint);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            let detail = truncate_detail(&e.to_string());
            tracing::warn!("Upstream body read error: {}", detail);
            trace!("Upstream body read error: {}", e);
            BodyReadError::Transport
        })?;
        if body.len().saturating_add(chunk.len()) > max_body {
            return Err(BodyReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The response to send the client, plus the usage the same payload reported.
///
/// Both come out of one parse: reading usage back off the serialized body meant
/// a parse, a serialize and a parse again, so a body near
/// `proxy.max_response_body_bytes` peaked at several times its own size.
fn transform_and_read_usage(
    upstream: &dyn UpstreamProvider,
    bytes: &[u8],
    model_name: &str,
) -> (Vec<u8>, UsageTokens) {
    // None means the body is not JSON: it goes back untouched, and there is no
    // usage to read out of it.
    let Some(value) = upstream.transform_value(bytes, model_name) else {
        return (bytes.to_vec(), UsageTokens::default());
    };
    let usage = parse_usage_value(&value);
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| bytes.to_vec());
    (body, usage)
}

/// Report an upstream error response, keeping its body out of the default log.
///
/// Upstreams routinely echo the request back in an error body, so the body
/// carries the caller's prompt and whatever PII was in it. The client response
/// and the request log's `error_message` both withhold it deliberately; warn is
/// on by default, so it withholds it too, and only debug and trace carry
/// content. Each level's arguments are evaluated only if that level is on, so
/// the default path does not even decode the bytes.
fn log_upstream_error_body(status: StatusCode, body: &[u8]) {
    warn!("[proxy] upstream error {} ({} bytes)", status, body.len());
    debug!(
        "[proxy] upstream error {}: {}",
        status,
        truncate_detail(&String::from_utf8_lossy(body))
    );
    trace!(
        "[proxy] upstream error {} body: {}",
        status,
        String::from_utf8_lossy(body)
    );
}

/// Build a 502 error for upstream redirect responses.
fn redirect_error(status: StatusCode, provider_name: &str) -> (StatusCode, Json<AitError>) {
    warn!(
        "[proxy] upstream returned redirect {} for '{}'",
        status, provider_name
    );
    AitError::upstream_error(
        502,
        "Ait does not support redirect policy. If the provider's base_url \
         has changed, please update the provider configuration.",
    )
    .into_response()
}

pub(crate) async fn proxy_non_streamed(
    state: AppState,
    client: reqwest::Client,
    request: Request,
    upstream: Arc<dyn UpstreamProvider>,
    model_name: &str,
    provider: &crate::db::Provider,
    start: Instant,
) -> Result<
    // The upstream's own status travels back with the response: the caller
    // records it, and the client sees what the upstream answered rather than a
    // 200 the proxy invented.
    (
        impl IntoResponse,
        UsageTokens,
        i64,
        usize,
        Option<String>,
        u16,
    ),
    (StatusCode, Json<AitError>),
> {
    trace!(
        model = model_name,
        "proxy_non_streamed: execute start, elapsed={}ms",
        start.elapsed().as_millis()
    );
    let timeout = Duration::from_secs(state.config.proxy.timeout_secs);
    // The pinned client carries no overall request timeout, so waiting for the
    // response headers is bounded here. Without it an upstream that trickles
    // headers holds the connection and its request slot open indefinitely;
    // the body read is bounded by the same cap below.
    let response = match tokio::time::timeout(timeout, client.execute(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            let detail = truncate_detail(&e.to_string());
            tracing::warn!(
                "Failed to connect to provider '{}': {}",
                provider.name,
                detail
            );
            trace!("Connection error for provider '{}': {}", provider.name, e);
            return Err(AitError::upstream_error(502, "upstream request failed").into_response());
        }
        Err(_) => {
            tracing::warn!(
                "Upstream '{}' sent no response headers within {}s",
                provider.name,
                state.config.proxy.timeout_secs
            );
            return Err(AitError::upstream_error(408, "upstream request timed out").into_response());
        }
    };
    trace!(
        model = model_name,
        "proxy_non_streamed: response received, elapsed={}ms",
        start.elapsed().as_millis()
    );

    let ttfb = start.elapsed().as_millis() as i64;
    let status = response.status();
    let upstream_id = upstream_request_id_header(response.headers());

    if status.is_redirection() {
        return Err(redirect_error(status, &provider.name));
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        "application/json".parse().unwrap(),
    );
    for (name, value) in collect_forwarded_headers(&state.forwarded_headers, response.headers()) {
        headers.insert(name, value);
    }

    trace!(
        model = model_name,
        "proxy_non_streamed: fetching body, elapsed={}ms",
        start.elapsed().as_millis()
    );
    let max_body = max_response_body_bytes(&state.config);
    let bytes = tokio::time::timeout(timeout, read_capped_body(response, max_body))
        .await
        .map_err(|_| AitError::upstream_error(408, "upstream read timeout").into_response())?
        .map_err(body_read_error_response)?;
    let upstream_id = upstream_id.or_else(|| parse_upstream_request_id(&bytes));
    trace!(
        model = model_name,
        body_size = bytes.len(),
        "proxy_non_streamed: body fetched, elapsed={}ms",
        start.elapsed().as_millis()
    );

    if !status.is_success() {
        log_upstream_error_body(status, &bytes);
        // Keep the upstream error body out of the client response; it may
        // contain internal paths or stack traces.  Only the status message
        // reaches the client, the body is recorded in the request log.
        return Err(
            AitError::upstream_error(status.as_u16(), "upstream request failed")
                .with_detail(format!("upstream returned {}", status.as_u16()))
                .into_response(),
        );
    }

    let body_size = bytes.len();
    let (body, usage) = transform_and_read_usage(upstream.as_ref(), &bytes, model_name);
    Ok((
        (status, headers, body),
        usage,
        ttfb,
        body_size,
        upstream_id,
        status.as_u16(),
    ))
}

/// `event` is the record the caller has already assembled: every field the
/// stream logs comes from the request, so passing them one by one meant a
/// thirteen-argument signature nobody could check at the call site.
pub(crate) async fn proxy_streamed(
    state: AppState,
    client: reqwest::Client,
    request: Request,
    upstream: Arc<dyn UpstreamProvider>,
    start: Instant,
    event: ProxyEvent,
) -> Result<Response, (StatusCode, Json<AitError>)> {
    let log_manager = state.log_manager.clone();
    let model_name_for_transform = event.model_name.clone();
    let mut base_event = ProxyEvent {
        // Owned by SseTransformStream in the success path — it writes the log
        // on stream completion via Drop.  The guard below holds a clone for
        // error coverage (before the stream is set up); it is suppressed once
        // execution succeeds so only the stream writes the final record.
        //
        // Streaming is the only thing that changes here: a streamed response
        // has no status until the last event, and the two are the caller's to
        // fill in for the non-streamed path.
        status: "200".to_string(),
        is_streaming: true,
        ..event
    };

    // Clone: covers execute / redirect / non-2xx errors before the stream
    // exists.  On success suppress_drop_log prevents the guard's Drop from
    // writing a duplicate 499 — only SseTransformStream::Drop logs the event.
    let mut guard = ProxyLogGuard::new(log_manager.clone(), base_event.clone(), start);

    trace!(
        model = base_event.model_name,
        "proxy_streamed: execute start"
    );
    let timeout = Duration::from_secs(state.config.proxy.timeout_secs);
    // Same bound as the non-streamed path below: the idle timeout only starts
    // once the headers arrive, so an upstream that never answers would hold
    // this request open indefinitely.
    let response = match tokio::time::timeout(timeout, client.execute(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            tracing::warn!(
                "Failed to connect to provider: {}",
                truncate_detail(&e.to_string())
            );
            trace!("Streamed connect error: {}", e);
            guard.event.error_message = Some("upstream connection failed".to_string());
            guard.finalize(&UsageTokens::default(), "502");
            return Err(AitError::upstream_error(502, "upstream request failed").into_response());
        }
        Err(_) => {
            tracing::warn!(
                "Upstream sent no response headers within {}s",
                state.config.proxy.timeout_secs
            );
            guard.event.error_message = Some("upstream request timed out".to_string());
            guard.finalize(&UsageTokens::default(), "408");
            return Err(AitError::upstream_error(408, "upstream request timed out").into_response());
        }
    };
    trace!(
        model = base_event.model_name,
        "proxy_streamed: response received"
    );

    let status = response.status();
    let upstream_id = upstream_request_id_header(response.headers());
    // The guard covers the error paths below; the stream gets it on success.
    guard.event.upstream_request_id = upstream_id.clone();

    if status.is_redirection() {
        guard.event.error_message = Some(format!("upstream returned redirect {}", status));
        guard.finalize(&UsageTokens::default(), "502");
        return Err(redirect_error(status, &base_event.provider_name));
    }

    if !status.is_success() {
        // Capped like every other body read. This one only reaches the log,
        // but an upstream that answered an error with a body that never ended
        // was read in full here, which is a memory-fatal path for a proxy.
        let body = tokio::time::timeout(
            timeout,
            read_capped_body(response, max_response_body_bytes(&state.config)),
        )
        .await
        .map_err(|_| AitError::upstream_error(408, "upstream read timeout").into_response())?
        .unwrap_or_default();
        log_upstream_error_body(status, &body);
        guard.event.error_message = Some(format!("upstream returned {}", status.as_u16()));
        guard.finalize(&UsageTokens::default(), &status.as_u16().to_string());
        return Err(AitError::upstream_error(
            status.as_u16(),
            "upstream request failed".to_string(),
        )
        .into_response());
    }

    // Success path: suppress the guard so only SseTransformStream::Drop
    // writes the log record.  Without this the guard's Drop would emit a 499
    // while the stream still holds the original (this clone) and logs it too.
    guard.suppress_drop_log();

    let mut stream_builder = Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache");

    for (name, value) in collect_forwarded_headers(&state.forwarded_headers, response.headers()) {
        stream_builder = stream_builder.header(name, value);
    }

    let raw_stream = response.bytes_stream().map(|result| {
        result.map_err(|e| {
            let detail = truncate_detail(&e.to_string());
            warn!("Stream error: {}", detail);
            trace!("Stream error: {}", e);
            std::io::Error::other(e)
        })
    });

    let idle_timeout = Duration::from_secs(state.config.proxy.sse_idle_timeout_secs);
    // `0` means "no cap" for the two guards below (`max_duration` and
    // `max_bytes`), the way it does for the body limits elsewhere in the
    // config. `sse_idle_timeout_secs` is deliberately not one of them: an idle
    // deadline of zero would end every stream on first poll, so the config
    // range check rejects that value at startup.
    let max_duration = match state.config.proxy.sse_max_duration_secs {
        0 => Duration::MAX,
        secs => Duration::from_secs(secs),
    };
    let max_bytes = max_response_body_bytes(&state.config);

    base_event.upstream_request_id = upstream_id;
    let sse_stream = SseTransformStream {
        inner: raw_stream,
        buf: bytes::BytesMut::new(),
        scanned: 0,
        upstream,
        model_name: model_name_for_transform,
        user_tokens: None,
        log_manager,
        event: base_event,
        start,
        done: false,
        shutdown_fut: Box::pin(state.shutdown_token.clone().cancelled_owned()),
        idle_timeout,
        idle_timer: Box::pin(sleep(idle_timeout)),
        max_duration,
        total_bytes: 0,
        max_bytes,
    };

    let body = Body::from_stream(sse_stream);
    let resp = stream_builder
        .body(body)
        .expect("static SSE headers are valid");
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ForwardedHeaders;
    use axum::http::{HeaderMap, StatusCode};

    #[test]
    fn body_read_error_keeps_transport_and_size_failures_apart() {
        let (status, err) = body_read_error_response(BodyReadError::Transport);
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(err.0.message.contains("interrupted"));

        let (status, err) = body_read_error_response(BodyReadError::TooLarge);
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(err.0.message.contains("too large"));
    }

    #[test]
    fn collect_forwarded_headers_filters_x_and_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "abc123".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "100".parse().unwrap());
        headers.insert("retry-after", "60".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("authorization", "Bearer sk-x".parse().unwrap());

        let collected = collect_forwarded_headers(&ForwardedHeaders::default(), &headers);
        assert_eq!(collected.len(), 3);
        let names: Vec<String> = collected
            .iter()
            .map(|(n, _)| n.as_str().to_string())
            .collect();
        assert!(names.contains(&"x-request-id".to_string()));
        assert!(names.contains(&"x-ratelimit-remaining".to_string()));
        assert!(names.contains(&"retry-after".to_string()));
    }

    #[test]
    fn collect_forwarded_headers_keeps_only_the_whitelisted_names() {
        // Not a denylist: `x-forwarded-*` and `x-real-ip` are dropped because
        // the default whitelist does not name them. `["*"]` relays them, so
        // this test pins the default, not a rule about the proxy chain.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "1.2.3.4".parse().unwrap());
        headers.insert("x-forwarded-host", "evil.example.com".parse().unwrap());
        headers.insert("x-forwarded-proto", "http".parse().unwrap());
        headers.insert("x-real-ip", "1.2.3.4".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "100".parse().unwrap());

        let collected = collect_forwarded_headers(&ForwardedHeaders::default(), &headers);
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].0, "x-ratelimit-remaining");
    }

    #[test]
    fn collect_forwarded_headers_drops_unnamed_credential_headers() {
        // Same mechanism as above: only `authorization` and `set-cookie` are
        // withheld unconditionally. These three are dropped because they are not
        // whitelisted, and `["*"]` would relay them.
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "sk-upstream-secret".parse().unwrap());
        headers.insert("x-auth-token", "t".parse().unwrap());
        headers.insert("x-authorization", "Bearer t".parse().unwrap());
        headers.insert("x-request-id", "abc".parse().unwrap());

        let names: Vec<String> = collect_forwarded_headers(&ForwardedHeaders::default(), &headers)
            .iter()
            .map(|(n, _)| n.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["x-request-id".to_string()]);
    }

    #[test]
    fn collect_forwarded_headers_empty_when_no_matches() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("content-length", "42".parse().unwrap());
        let collected = collect_forwarded_headers(&ForwardedHeaders::default(), &headers);
        assert!(collected.is_empty());
    }

    /// Collects the formatted log output of a block so a test can assert what a
    /// given max level does and does not emit.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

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

    fn capture_logs(max_level: tracing::Level, emit: impl FnOnce()) -> String {
        let sink = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_max_level(max_level)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn upstream_error_body_is_withheld_at_warn_level() {
        // Upstreams echo the request back, so this body carries the prompt.
        let body = br#"{"error":{"message":"invalid messages[0].content: my-secret-prompt"}}"#;

        let at_warn = capture_logs(tracing::Level::WARN, || {
            log_upstream_error_body(StatusCode::BAD_REQUEST, body);
        });
        assert!(at_warn.contains("upstream error 400"), "{at_warn}");
        assert!(
            at_warn.contains(&format!("{} bytes", body.len())),
            "{at_warn}"
        );
        assert!(!at_warn.contains("my-secret-prompt"), "{at_warn}");
        assert!(!at_warn.contains("messages"), "{at_warn}");

        let at_trace = capture_logs(tracing::Level::TRACE, || {
            log_upstream_error_body(StatusCode::BAD_REQUEST, body);
        });
        assert!(at_trace.contains("my-secret-prompt"), "{at_trace}");
    }

    #[test]
    fn transform_and_read_usage_returns_the_body_and_its_usage() {
        let provider =
            crate::providers::OpenAICompatProvider::new(crate::test_utils::test_provider_core());
        let bytes = br#"{"usage":{"prompt_tokens":3,"completion_tokens":4}}"#;
        let (body, usage) = transform_and_read_usage(&provider, bytes, "my-model");

        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["model"], "my-model");
        assert_eq!(val["system_fingerprint"], "ait-proxy");
        assert_eq!(usage.prompt_tokens, Some(3));
        assert_eq!(usage.completion_tokens, Some(4));
        assert_eq!(usage.total_tokens, Some(7));
    }

    #[test]
    fn transform_and_read_usage_passes_non_json_through_without_usage() {
        let provider =
            crate::providers::OpenAICompatProvider::new(crate::test_utils::test_provider_core());
        let bytes = b"not json at all";
        let (body, usage) = transform_and_read_usage(&provider, bytes, "my-model");

        assert_eq!(body, bytes);
        assert_eq!(usage.prompt_tokens, None);
        assert_eq!(usage.total_tokens, None);
    }

    #[test]
    fn redirect_error_returns_502() {
        let (status, json) = redirect_error(StatusCode::MOVED_PERMANENTLY, "test-provider");
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(json.0.code, 502);
        assert!(json.0.message.contains("redirect"));
    }
}
