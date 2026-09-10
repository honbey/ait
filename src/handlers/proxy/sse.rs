use core::time::Duration;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use futures_util::Stream;
use tokio::time::Sleep;
use tokio_util::sync::WaitForCancellationFutureOwned;

use crate::db::{LogManager, ProxyEvent};
use crate::providers::UpstreamProvider;

use super::guard::{ID_KEY, USAGE_KEY, UsageTokens, parse_upstream_request_id, parse_usage};

/// Cap for the event buffer. Standard SSE events are small; a buffer that
/// exceeds this without an event boundary is either an NDJSON-style stream
/// (split at the last newline) or a broken upstream (fail the stream).
const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;

/// The error object a stream the proxy cut short ends with.
///
/// An upstream that kept sending after its own `[DONE]` makes the client see
/// `[DONE]` twice. That is harmless: the SSE spec has clients stop at the
/// first, and it is what that upstream already did before this existed.
///
/// The response is already committed as 200 `text/event-stream`, so a failure
/// can only be reported inside the stream: bytes that just stop are
/// indistinguishable from a complete answer. OpenAI clients read `error` off a
/// data line and stop at `[DONE]`, which is why both are sent. Built here
/// rather than through `transform_response`: this is the proxy's own message,
/// not upstream content, and it must reach the client verbatim.
fn terminal_error_chunk(status: &str, msg: &str) -> bytes::Bytes {
    let body = serde_json::json!({
        "error": {"message": msg, "type": "upstream_error", "code": status},
    });
    bytes::Bytes::from(format!("data: {body}\n\ndata: [DONE]\n\n"))
}

/// Whether `needle` occurs anywhere in `haystack`.
///
/// Used to gate the per-event JSON parses below: building a
/// `serde_json::Value` to look for a field costs far more than a scan for the
/// field's name, and a payload without the name cannot produce a value anyway.
///
/// The naive scan is deliberate, and the sizes are what make it the right
/// choice: inputs are single SSE data lines - tens to a few hundred bytes,
/// bounded in the worst case by `MAX_SSE_BUFFER_BYTES` - against needles of
/// four and seven bytes, so this is a few hundred byte comparisons, well under
/// a microsecond. `memchr::memmem` builds a finder with its skip table per
/// call, which costs more than the scan it would replace at this size; it only
/// pays off with a cached `Finder` over much longer haystacks. Re-measure
/// before changing either the bound above or the shape of what is scanned.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    // `windows` panics when the needle is longer than the haystack.
    needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub(crate) struct SseTransformStream<S> {
    pub(crate) inner: S,
    pub(crate) buf: bytes::BytesMut,
    /// Bytes of `buf` already scanned for an event boundary. Each scan only
    /// inspects the tail beyond this offset (keeping the last 3 bytes
    /// unscanned so a `\r\n\r\n` boundary straddling two chunks is not
    /// missed), which keeps the search linear in new bytes instead of
    /// rescanning the whole buffer on every poll.
    pub(crate) scanned: usize,
    pub(crate) upstream: Arc<dyn UpstreamProvider>,
    pub(crate) model_name: String,
    pub(crate) user_tokens: Option<UsageTokens>,
    pub(crate) log_manager: LogManager,
    pub(crate) event: ProxyEvent,
    pub(crate) start: Instant,
    pub(crate) shutdown_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    pub(crate) done: bool,
    pub(crate) idle_timeout: Duration,
    /// Wakes the task when the idle deadline expires. Without it a silent
    /// upstream leaves the task parked forever, because returning
    /// `Poll::Pending` from the inner stream does not re-poll this one.
    pub(crate) idle_timer: Pin<Box<Sleep>>,
    /// Hard cap on total stream lifetime; an upstream that trickles a byte
    /// before each idle deadline would otherwise hold the connection open
    /// indefinitely.
    pub(crate) max_duration: Duration,
    /// Cumulative bytes forwarded, capped so a long-lived stream cannot exceed
    /// the configured response size limit across many events.
    pub(crate) total_bytes: usize,
    pub(crate) max_bytes: usize,
}

impl<S> SseTransformStream<S> {
    fn find_event_boundary(&mut self) -> Option<usize> {
        let start = self.scanned.min(self.buf.len());
        let hay = &self.buf[start..];
        // Both terminators are located and the earlier one wins. Returning
        // CRLF whenever it appears anywhere in the buffer would skip an event
        // that had already ended with a bare LF, holding it back until the
        // next CRLF-terminated event arrived.
        let crlf = hay
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| start + i + 4);
        let lf = hay
            .windows(2)
            .position(|w| w == b"\n\n")
            .map(|i| start + i + 2);
        match (crlf, lf) {
            (Some(crlf), Some(lf)) => Some(crlf.min(lf)),
            (Some(crlf), None) => Some(crlf),
            (None, Some(lf)) => Some(lf),
            (None, None) => {
                // Nothing found: mark the scan position, keeping the last 3
                // bytes unmarked so a boundary completed by the next chunk is
                // still seen.
                self.scanned = self.buf.len().saturating_sub(3);
                None
            }
        }
    }

    /// If the buffer exceeds the cap without an event boundary, split at the
    /// last newline (NDJSON-style streams) or fail if there is no newline at all.
    fn force_split_oversized(&mut self) -> Result<Option<usize>, String> {
        if self.buf.len() <= MAX_SSE_BUFFER_BYTES {
            return Ok(None);
        }
        match self.buf.iter().rposition(|&b| b == b'\n') {
            Some(i) => Ok(Some(i + 1)),
            None => Err("SSE buffer exceeded cap without a line boundary".to_string()),
        }
    }

    /// Fail the stream with a status and message, discarding the buffered
    /// bytes and telling the client why. `done` is set, so the next poll ends
    /// the stream after this one chunk.
    ///
    /// The chunk is deliberately left out of `response_body_size`: that field
    /// counts what upstream sent, and this is the proxy's own message.
    fn fail_stream(
        &mut self,
        status: &str,
        msg: &str,
    ) -> Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
        self.event.status = status.to_string();
        self.event.error_message = Some(msg.to_string());
        self.done = true;
        self.finalize_log();
        Poll::Ready(Some(Ok(terminal_error_chunk(status, msg))))
    }

    fn split_event(&mut self, event_end: usize) -> bytes::Bytes {
        let event = self.buf.split_to(event_end);
        self.scanned = 0;
        let transformed = self.transform_event(&event);
        self.event.response_body_size =
            Some(self.event.response_body_size.unwrap_or(0) + transformed.len() as i64);
        bytes::Bytes::from(transformed)
    }

    fn try_extract_usage_from(&mut self, payload: &[u8]) {
        // `usage` only ever appears in the terminal event, but every data line
        // used to be parsed to look for it. A payload without the field cannot
        // yield a count, so skip the parse instead.
        if !contains_bytes(payload, USAGE_KEY) {
            return;
        }
        let tokens = parse_usage(payload);
        if tokens.prompt_tokens.is_some_and(|v| v > 0)
            || tokens.completion_tokens.is_some_and(|v| v > 0)
            || tokens.total_tokens.is_some_and(|v| v > 0)
        {
            self.user_tokens = Some(tokens);
        }
    }

    fn record_ttfb(&mut self) {
        if self.event.time_to_first_token_ms.is_none() {
            self.event.time_to_first_token_ms = Some(self.start.elapsed().as_millis() as i64);
        }
    }

    /// Re-arm the idle deadline. Called whenever upstream data arrives; the
    /// timer is what actually wakes this task when upstream goes silent.
    fn reset_idle_timer(&mut self) {
        let deadline = tokio::time::Instant::from_std(Instant::now() + self.idle_timeout);
        self.idle_timer.as_mut().reset(deadline);
    }

    /// End the stream with a 504, recording `msg` as the failure reason.
    /// Ends the stream because the proxy's own clock ran out, not because
    /// upstream did. Same terminal chunk as [`Self::fail_stream`]: a stream
    /// that just stops is indistinguishable from a complete one, and this
    /// deadline is invisible to the client otherwise.
    fn timeout_stream(&mut self, msg: &str) -> Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
        tracing::warn!(
            model = self.event.model_name,
            provider = self.event.provider_name,
            "{}",
            msg
        );
        self.fail_stream("504", msg)
    }

    fn finalize_log(&mut self) {
        if let Some(usage) = self.user_tokens.take() {
            // Same seeding rule as ProxyLogGuard::finalize: the request path
            // seeds prompt_tokens with a body-size estimate, so an upstream
            // that reports usage without a prompt count must not erase it.
            let seeded = self.event.prompt_tokens;
            self.event.prompt_tokens = usage.prompt_tokens.or(seeded);
            self.event.completion_tokens = usage.completion_tokens;
            self.event.total_tokens = usage.total_tokens;
            self.event.cached_tokens = usage.cached_tokens;
        }
        self.event.latency_ms = self.start.elapsed().as_millis() as i64;
        self.log_manager.log_proxy(self.event.clone());
    }

    fn finalize_stream(&mut self) -> Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
        self.done = true;
        self.record_ttfb();

        // A stream is not required to end on a blank line, so the tail of the
        // buffer is an event like any other and gets the same treatment: usage
        // is read out of it and it is counted, both before the record below is
        // written. Sending it through `transform_response` whole used to skip
        // both - it is not how a complete event is handled either, so the last
        // event also missed the model the proxy stamps on it.
        //
        // Which is why it goes out through `split_event` rather than being
        // transformed here: that transforms the bytes, counts them and empties
        // the buffer, leaving one rule for how forwarded bytes are tallied
        // instead of a second copy of it here to drift away from the first.
        let flushed = (!self.buf.is_empty()).then(|| self.split_event(self.buf.len()));
        self.finalize_log();

        match flushed {
            Some(chunk) => Poll::Ready(Some(Ok(chunk))),
            None => Poll::Ready(None),
        }
    }

    /// Take the upstream's id from a payload when the response header did not
    /// carry one; later events repeat it, so only the first one matters.
    fn try_extract_upstream_request_id(&mut self, payload: &[u8]) {
        if self.event.upstream_request_id.is_none() && contains_bytes(payload, ID_KEY) {
            self.event.upstream_request_id = parse_upstream_request_id(payload);
        }
    }

    fn transform_event(&mut self, event: &[u8]) -> Vec<u8> {
        let Ok(text) = std::str::from_utf8(event) else {
            return event.to_vec();
        };

        // Byte buffer, not String: `transform_response` already yields bytes,
        // so this avoids a utf8 round trip and a final whole-buffer copy.
        let mut out = Vec::with_capacity(event.len() + 64);
        for line in text.lines() {
            // SSE allows `data:` with or without one separating space; the
            // space is not part of the payload, and upstreams emit both forms.
            //
            // One `data:` line in, one out. The spec also allows several per
            // event, rejoined with a newline by the client, and those still
            // travel correctly - what an upstream like that loses is the
            // injection only, because `transform_response` then sees a
            // fragment rather than a document, which is not JSON and so passes
            // through untouched. Rejoining would mean buffering a whole event
            // before emitting it, which is not worth it for upstreams none of
            // the targeted ones are: OpenAI-compatible streams put one JSON
            // document on one line.
            let payload = line
                .strip_prefix("data:")
                .map(|rest| rest.strip_prefix(' ').unwrap_or(rest));
            if let Some(payload) = payload {
                self.try_extract_usage_from(payload.as_bytes());
                self.try_extract_upstream_request_id(payload.as_bytes());
                let transformed = self
                    .upstream
                    .transform_response(payload.as_bytes(), &self.model_name);
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(&transformed);
                out.push(b'\n');
            } else if !line.is_empty() || !out.ends_with(b"\n\n") {
                out.extend_from_slice(line.as_bytes());
                out.push(b'\n');
            }
        }
        out
    }
}

impl<S> Drop for SseTransformStream<S> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.event.status = "499".to_string();
        self.finalize_log();
    }
}

impl<S> Stream for SseTransformStream<S>
where
    S: Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<bytes::Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.done {
            return Poll::Ready(None);
        }

        if this.start.elapsed() >= this.max_duration {
            return this.timeout_stream("SSE stream exceeded max duration");
        }

        // The idle deadline can only fire if something wakes this task, so the
        // timer is polled on every turn. Returning Pending below leaves the
        // timer as the sole wake-up source for a silent upstream.
        if Pin::new(&mut this.idle_timer).poll(cx).is_ready() {
            return this.timeout_stream("SSE stream idle timeout");
        }

        if let Some(event_end) = this.find_event_boundary() {
            return Poll::Ready(Some(Ok(this.split_event(event_end))));
        }
        match this.force_split_oversized() {
            Ok(Some(event_end)) => return Poll::Ready(Some(Ok(this.split_event(event_end)))),
            Ok(None) => {}
            Err(msg) => {
                tracing::warn!(
                    model = this.event.model_name,
                    provider = this.event.provider_name,
                    "{}",
                    msg
                );
                return this.fail_stream("502", &msg);
            }
        }

        if Pin::new(&mut this.shutdown_fut).poll(cx).is_ready() {
            return this.finalize_stream();
        }

        loop {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    this.reset_idle_timer();
                    this.total_bytes += bytes.len();
                    if this.total_bytes > this.max_bytes {
                        return this.fail_stream("502", "SSE stream exceeded max response size");
                    }
                    this.buf.extend_from_slice(&bytes);
                    this.record_ttfb();
                    if let Some(event_end) = this.find_event_boundary() {
                        return Poll::Ready(Some(Ok(this.split_event(event_end))));
                    }
                    match this.force_split_oversized() {
                        Ok(Some(event_end)) => {
                            return Poll::Ready(Some(Ok(this.split_event(event_end))));
                        }
                        Ok(None) => {}
                        Err(msg) => {
                            tracing::warn!(
                                model = this.event.model_name,
                                provider = this.event.provider_name,
                                "{}",
                                msg
                            );
                            return this.fail_stream("502", &msg);
                        }
                    }
                }
                Poll::Ready(Some(Err(e))) => {
                    // Brief on purpose: the request log is readable from the
                    // console, and a transport error carries the upstream URL.
                    this.event.error_message = Some("upstream stream error".to_string());
                    this.finalize_log();
                    this.done = true;
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(None) => return this.finalize_stream(),
                // The idle timer polled above is the wake-up source here;
                // re-checking elapsed time would never run without it.
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::LogManager;
    use crate::providers::UpstreamProvider;
    use crate::test_utils::{create_test_state_fast_logs, make_proxy_event};
    use futures_util::stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::time::sleep;
    use tokio_util::sync::CancellationToken;

    struct MockUpstream {
        core: crate::providers::ProviderCore,
    }

    impl UpstreamProvider for MockUpstream {
        fn core(&self) -> &crate::providers::ProviderCore {
            &self.core
        }
    }

    fn make_stream(
        inner: impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
        log_manager: LogManager,
    ) -> SseTransformStream<impl Stream<Item = Result<bytes::Bytes, std::io::Error>>> {
        make_stream_with(
            inner,
            log_manager,
            Duration::from_secs(60),
            Duration::MAX,
            usize::MAX,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn make_stream_with(
        inner: impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
        log_manager: LogManager,
        idle_timeout: Duration,
        max_duration: Duration,
        max_bytes: usize,
    ) -> SseTransformStream<impl Stream<Item = Result<bytes::Bytes, std::io::Error>>> {
        let token = CancellationToken::new();
        SseTransformStream {
            inner,
            buf: bytes::BytesMut::new(),
            scanned: 0,
            upstream: Arc::new(MockUpstream {
                core: crate::test_utils::test_provider_core(),
            }),
            model_name: "test-model".to_string(),
            user_tokens: None,
            log_manager,
            event: make_proxy_event("test-model", "200", 0),
            start: Instant::now(),
            done: false,
            shutdown_fut: Box::pin(token.cancelled_owned()),
            idle_timeout,
            idle_timer: Box::pin(sleep(idle_timeout)),
            max_duration,
            total_bytes: 0,
            max_bytes,
        }
    }

    fn poll_stream<S: Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin>(
        s: &mut S,
    ) -> Option<Result<bytes::Bytes, std::io::Error>> {
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match Pin::new(s).poll_next(&mut cx) {
            Poll::Ready(item) => item,
            Poll::Pending => None,
        }
    }

    #[tokio::test]
    async fn find_event_boundary_double_newline() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf.extend_from_slice(b"data: hello\n\ndata: world\n\n");
        assert_eq!(s.find_event_boundary(), Some(13));
    }

    #[tokio::test]
    async fn find_event_boundary_crlf() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf.extend_from_slice(b"data: hello\r\n\r\ndata: world");
        assert_eq!(s.find_event_boundary(), Some(15));
    }

    #[tokio::test]
    async fn find_event_boundary_no_boundary() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf.extend_from_slice(b"data: hello without boundary");
        assert_eq!(s.find_event_boundary(), None);
    }

    #[tokio::test]
    async fn find_event_boundary_crlf_straddling_chunks() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        // A \r\n\r\n completed by the second chunk must still be found even
        // though the first scan already advanced the cursor past its start.
        s.buf.extend_from_slice(b"ab\r\n");
        assert_eq!(s.find_event_boundary(), None);
        s.buf.extend_from_slice(b"\r\nx");
        assert_eq!(s.find_event_boundary(), Some(6));
    }

    #[tokio::test]
    async fn find_event_boundary_lf_straddling_chunks() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf.extend_from_slice(b"a\n");
        assert_eq!(s.find_event_boundary(), None);
        s.buf.extend_from_slice(b"\nb");
        assert_eq!(s.find_event_boundary(), Some(3));
    }

    fn stream_with_buffer(
        buf: &[u8],
    ) -> SseTransformStream<impl Stream<Item = Result<bytes::Bytes, std::io::Error>>> {
        let (state, _dir) = create_test_state_fast_logs();
        let mut s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, std::io::Error>>::new()),
            state.log_manager,
        );
        s.buf.extend_from_slice(buf);
        s
    }

    #[tokio::test]
    async fn find_event_boundary_takes_the_earliest_terminator() {
        // The first event ends with a bare LF, the second with CRLF. Preferring
        // CRLF would hold the first event back until the second arrived.
        let mut s = stream_with_buffer(b"data: one\n\ndata: two\r\n\r\n");
        assert_eq!(s.find_event_boundary(), Some(11));
    }

    #[tokio::test]
    async fn find_event_boundary_still_takes_crlf_when_it_comes_first() {
        // Same mix, other order: the CRLF boundary is the earlier one, so it
        // wins — the fix must not simply prefer LF.
        let mut s = stream_with_buffer(b"data: one\r\n\r\ndata: two\n\n");
        assert_eq!(s.find_event_boundary(), Some(13));
    }

    #[tokio::test]
    async fn a_mixed_terminator_buffer_still_emits_two_events() {
        // What the client sees was always correct — `transform_event` re-emits
        // the blank line — so the fix is about flushing sooner, not about
        // repairing the payload.
        let mut s = stream_with_buffer(b"data: one\n\ndata: two\r\n\r\n");
        let out = s.transform_event(&s.buf.clone());
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("\n\n").count(), 2, "output was {text:?}");
    }

    #[tokio::test]
    async fn transform_event_records_the_upstream_request_id() {
        let (state, _dir) = create_test_state_fast_logs();
        let mut s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        s.transform_event(b"data: {\"id\":\"chatcmpl-9\",\"choices\":[]}\n\n");
        assert_eq!(s.event.upstream_request_id.as_deref(), Some("chatcmpl-9"));
        // A header-sourced id wins over whatever later payloads carry.
        s.event.upstream_request_id = Some("from-header".to_string());
        s.transform_event(b"data: {\"id\":\"chatcmpl-10\"}\n\n");
        assert_eq!(s.event.upstream_request_id.as_deref(), Some("from-header"));
    }

    #[tokio::test]
    async fn transform_event_rewrites_data_lines() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        let event = b"data: {\"choices\":[]}\n\n";
        let transformed = s.transform_event(event);
        let text = std::str::from_utf8(&transformed).unwrap();
        assert!(text.contains("data: "));
        assert!(text.contains("model"));
        assert!(text.contains("ait-proxy"));
    }

    #[tokio::test]
    async fn transform_event_rewrites_data_lines_without_space() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        // SSE permits `data:` with no separating space; upstreams emit both
        // forms and both carry a payload that must be transformed.
        let event = b"data:{\"choices\":[]}\n\n";
        let transformed = s.transform_event(event);
        let text = std::str::from_utf8(&transformed).unwrap();
        assert!(
            text.contains("ait-proxy"),
            "payload must be transformed: {text}"
        );
    }

    #[tokio::test]
    async fn transform_event_non_utf8_passthrough() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        let event = &[0xFF, 0xFE, 0xFD];
        let transformed = s.transform_event(event);
        assert_eq!(transformed, event);
    }

    #[tokio::test]
    async fn try_extract_usage_captures_tokens() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        let payload = br#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        s.try_extract_usage_from(payload);
        assert_eq!(s.user_tokens.as_ref().unwrap().prompt_tokens, Some(10));
        assert_eq!(s.user_tokens.as_ref().unwrap().total_tokens, Some(15));
    }

    #[tokio::test]
    async fn try_extract_usage_ignores_zero_tokens() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        let payload = br#"{"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#;
        s.try_extract_usage_from(payload);
        assert!(s.user_tokens.is_none());
    }

    /// A stream is not required to end on a blank line, and the event left in
    /// the buffer when upstream ends is the one that carries `usage`. Flushing
    /// that tail as one blob used to skip the extraction, so the counts fell
    /// back to the estimate seeded from the request body.
    #[tokio::test]
    async fn usage_in_a_final_event_without_a_blank_line_is_captured() {
        let (state, _dir) = create_test_state_fast_logs();
        let mut s = make_stream(
            stream::iter(vec![Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                b"data: {\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n",
            ))]),
            state.log_manager,
        );

        // One poll: the tail is flushed and the stream ends in the same turn.
        let flushed = poll_stream(&mut s).expect("the unterminated tail must be forwarded");
        assert!(poll_stream(&mut s).is_none());

        let tail = flushed.expect("the tail is not an error");
        let text = std::str::from_utf8(&tail).unwrap();
        // The other half of the fix, and the one that changes what the client
        // receives: the tail is an event like any other now, so it carries the
        // fields the proxy stamps on one. Passing it to `transform_response`
        // whole meant it arrived as `data: {...}`, which is not JSON, so
        // nothing was injected.
        assert!(
            text.contains("\"model\":\"test-model\""),
            "the tail must carry the model: {text}"
        );
        assert!(
            text.contains("\"system_fingerprint\":\"ait-proxy\""),
            "the tail must carry the fingerprint: {text}"
        );

        assert_eq!(s.event.prompt_tokens, Some(7));
        assert_eq!(s.event.total_tokens, Some(10));
        assert!(
            s.event.response_body_size.unwrap_or(0) > 0,
            "upstream bytes that reached the client must be counted"
        );
    }

    #[test]
    fn contains_bytes_needs_the_whole_needle() {
        // A payload shorter than the needle must not panic inside `windows`,
        // and a near miss must not count as a hit.
        assert!(!contains_bytes(b"\"us", b"\"usage\""));
        assert!(contains_bytes(b"{\"usage\":{}}", b"\"usage\""));
        assert!(!contains_bytes(b"{\"user\":1}", b"\"usage\""));
    }

    #[tokio::test]
    async fn finalize_log_keeps_seeded_prompt_estimate_without_upstream_prompt() {
        let (state, _dir) = create_test_state_fast_logs();
        let mut s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, std::io::Error>>::new()),
            state.log_manager,
        );
        // The request path seeds an estimate; the upstream reports usage with
        // only a completion count.
        s.event.prompt_tokens = Some(42);
        s.try_extract_usage_from(br#"{"usage":{"completion_tokens":5,"total_tokens":5}}"#);
        s.finalize_log();
        s.done = true;
        assert_eq!(s.event.prompt_tokens, Some(42));
        assert_eq!(s.event.completion_tokens, Some(5));
    }

    #[tokio::test]
    async fn force_split_oversized_under_cap_returns_none() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf.extend_from_slice(b"small buffer");
        assert_eq!(s.force_split_oversized().unwrap(), None);
    }

    #[tokio::test]
    async fn force_split_oversized_with_newline_splits() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf
            .extend_from_slice(&vec![b'x'; MAX_SSE_BUFFER_BYTES + 100]);
        s.buf.extend_from_slice(b"\n");
        s.buf.extend_from_slice(b"remaining");
        let result = s.force_split_oversized().unwrap();
        assert!(result.is_some());
        assert!(result.unwrap() > MAX_SSE_BUFFER_BYTES);
    }

    #[tokio::test]
    async fn force_split_oversized_no_newline_returns_error() {
        let (state, _dir) = create_test_state_fast_logs();
        let s = make_stream(
            stream::iter(Vec::<Result<bytes::Bytes, _>>::new()),
            state.log_manager,
        );
        let mut s = s;
        s.buf
            .extend_from_slice(&vec![b'x'; MAX_SSE_BUFFER_BYTES + 100]);
        assert!(s.force_split_oversized().is_err());
    }

    #[tokio::test]
    async fn stream_processes_complete_event() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
            Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n")),
            Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n")),
        ];
        let mut s = make_stream(stream::iter(chunks), state.log_manager);
        let item = poll_stream(&mut s);
        assert!(item.is_some());
        let chunk = item.unwrap().unwrap();
        let text = std::str::from_utf8(&chunk).unwrap();
        assert!(text.contains("data: "));
    }

    #[tokio::test]
    async fn stream_finalizes_on_inner_end() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> =
            vec![Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n"))];
        let mut s = make_stream(stream::iter(chunks), state.log_manager);
        let _first = poll_stream(&mut s);
        let second = poll_stream(&mut s);
        assert!(second.is_none());
        assert!(s.done);
    }

    #[tokio::test]
    async fn stream_propagates_inner_error() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "upstream gone",
        ))];
        let mut s = make_stream(stream::iter(chunks), state.log_manager);
        let item = poll_stream(&mut s);
        assert!(item.is_some());
        assert!(item.unwrap().is_err());
        assert!(s.done);
    }

    #[tokio::test]
    async fn drop_without_done_writes_499_log() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![];
        let s = make_stream(stream::iter(chunks), state.log_manager);
        assert!(!s.done);
        drop(s);
    }

    #[tokio::test]
    async fn stream_fail_on_oversized_buffer_without_newline() {
        let (state, _dir) = create_test_state_fast_logs();
        // Feed a single chunk larger than MAX_SSE_BUFFER_BYTES with no newline,
        // so force_split_oversized returns Err and poll_next calls fail_stream.
        let big = bytes::Bytes::from(vec![b'x'; MAX_SSE_BUFFER_BYTES + 100]);
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![Ok(big)];
        let mut s = make_stream(stream::iter(chunks), state.log_manager);
        let item = poll_stream(&mut s).expect("a cut-off stream must say why");
        let item = item.expect("the final event must not be an error");
        let text = std::str::from_utf8(&item).unwrap();
        assert!(text.contains("data: [DONE]"), "stream must end with [DONE]");
        assert!(poll_stream(&mut s).is_none(), "stream must end after it");
        assert!(s.done);
        assert_eq!(s.event.status, "502");
        assert!(s.event.error_message.is_some());
    }

    #[tokio::test]
    async fn finalize_stream_flushes_remaining_buffer() {
        let (state, _dir) = create_test_state_fast_logs();
        // Feed an event followed by an incomplete chunk (no trailing newline).
        // The first poll yields the complete event; the second poll hits
        // Poll::Ready(None) on the inner stream and finalize_stream should
        // flush the remaining buffer as a final chunk.
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
            Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n")),
            Ok(bytes::Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}",
            )),
        ];
        let mut s = make_stream(stream::iter(chunks), state.log_manager);
        let first = poll_stream(&mut s);
        assert!(first.is_some());
        let second = poll_stream(&mut s);
        assert!(second.is_some());
        let chunk = second.unwrap().unwrap();
        let text = std::str::from_utf8(&chunk).unwrap();
        assert!(text.contains("data: "));
        assert!(s.done);
    }

    #[tokio::test]
    async fn stream_idle_timer_ends_silent_upstream() {
        let (state, _dir) = create_test_state_fast_logs();
        // A silent upstream leaves the task parked after Pending; only the idle
        // timer can wake it again.
        let mut s = make_stream_with(
            stream::pending::<Result<bytes::Bytes, std::io::Error>>(),
            state.log_manager,
            Duration::from_millis(50),
            Duration::MAX,
            usize::MAX,
        );
        assert!(poll_stream(&mut s).is_none());
        assert!(!s.done, "stream must still be open before the deadline");

        tokio::time::sleep(Duration::from_millis(120)).await;

        let last = poll_stream(&mut s).expect("an idle timeout must say why");
        let last = last.expect("the final event must not be an error");
        assert!(std::str::from_utf8(&last).unwrap().contains("data: [DONE]"));
        assert!(poll_stream(&mut s).is_none());
        assert!(s.done);
        assert_eq!(s.event.status, "504");
    }

    #[tokio::test]
    async fn stream_exceeding_max_duration_is_cut_off() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> =
            vec![Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n"))];
        let mut s = make_stream_with(
            stream::iter(chunks),
            state.log_manager,
            Duration::from_secs(60),
            Duration::ZERO,
            usize::MAX,
        );
        let last = poll_stream(&mut s).expect("a cut-off stream must say why");
        let last = last.expect("the final event must not be an error");
        let text = std::str::from_utf8(&last).unwrap();
        assert!(text.contains("max duration"), "{text:?}");
        assert!(text.contains("data: [DONE]"), "{text:?}");
        assert!(poll_stream(&mut s).is_none());
        assert!(s.done);
        assert_eq!(s.event.status, "504");
    }

    #[tokio::test]
    async fn stream_exceeding_max_bytes_ends_with_error_and_done() {
        let (state, _dir) = create_test_state_fast_logs();
        let chunks: Vec<Result<bytes::Bytes, std::io::Error>> =
            vec![Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n"))];
        let mut s = make_stream_with(
            stream::iter(chunks),
            state.log_manager,
            Duration::from_secs(60),
            Duration::MAX,
            1,
        );
        let chunk = poll_stream(&mut s).expect("a cut-off stream must say why");
        let chunk = chunk.expect("the final event must not be an error");
        let text = std::str::from_utf8(&chunk).unwrap();
        let payload = text.strip_prefix("data: ").unwrap();
        let (payload, _) = payload.split_once("\n\n").unwrap();
        let error: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(error["error"]["code"], "502");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("max response size"))
        );
        assert!(
            text.contains("data: [DONE]"),
            "clients stop reading at [DONE]: {text:?}"
        );
        // Proxy-generated, so it must not be rewritten as upstream content.
        assert!(
            !text.contains("ait-proxy"),
            "terminal chunk must pass through verbatim: {text:?}"
        );
        assert!(poll_stream(&mut s).is_none(), "stream must end after it");
        assert!(s.done);
        assert_eq!(s.event.status, "502");
    }

    #[tokio::test]
    async fn stream_data_resets_idle_timer() {
        let (state, _dir) = create_test_state_fast_logs();
        // Two chunks separated by a wait shorter than the idle timeout: the
        // stream must survive because each chunk re-arms the deadline.
        let mut s = make_stream_with(
            stream::iter(vec![
                Ok(bytes::Bytes::from_static(b"data: {\"choices\":[]}\n\n")),
                Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n")),
            ]),
            state.log_manager,
            Duration::from_millis(200),
            Duration::MAX,
            usize::MAX,
        );
        assert!(poll_stream(&mut s).is_some());
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(poll_stream(&mut s).is_some());
        assert!(!s.done);
    }
}
