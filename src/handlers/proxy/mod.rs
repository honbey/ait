use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Extension, Json as AxumJson,
    extract::{Json, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use tracing::{debug, trace, warn};

use crate::app::{AppState, acquire_gate};
use crate::db::{ApiKeyContext, ProxyEvent, RequestId};
use crate::error::{AitError, internal_error};
use crate::ssrf;
use crate::utils::mask_sensitive_value;

mod exec;
mod guard;
mod resolve;
mod sse;

use exec::{proxy_non_streamed, proxy_streamed};
use guard::{ProxyLogGuard, UsageTokens};
use resolve::{cached_upstream, resolve_model_and_provider};

/// Parse a request body, capturing its length before the raw bytes go away.
///
/// The caller needs the length for the size cap and the prompt-token estimate,
/// and the `Bytes` is consumed here — so this is the only place it can be
/// read. Moving the `Bytes` in rather than borrowing it is what lets the
/// buffer be released when this returns instead of when the handler does.
fn parse_body(
    body: bytes::Bytes,
) -> Result<(serde_json::Value, usize), (StatusCode, Json<AitError>)> {
    let body_len = body.len();
    let parsed = serde_json::from_slice(&body)
        .map_err(|_| AitError::bad_request("invalid request body").into_response())?;
    Ok((parsed, body_len))
}

/// Upper bound on a client-supplied model name, in bytes.
///
/// The name is used verbatim as a cache key, so an unbounded one lets a single
/// request pin a multi-megabyte `String` in the model caches - the body cap is
/// the only limit otherwise. Real names are created through the admin API,
/// which caps them at 128 characters, so this only rejects abuse.
///
/// Counted in bytes rather than characters: the cap exists to bound an
/// allocation, which is what `str::len` measures.
const MAX_MODEL_NAME_BYTES: usize = 256;

/// One OpenAI-compatible endpoint: identical to its siblings except for the
/// path the request is forwarded to.
macro_rules! proxy_endpoint {
    ($name:ident, $upstream_path:literal) => {
        pub async fn $name(
            State(state): State<AppState>,
            Extension(api_key): Extension<ApiKeyContext>,
            Extension(client_ip): Extension<Option<IpAddr>>,
            Extension(request_id): Extension<RequestId>,
            body: bytes::Bytes,
        ) -> Result<Response, (StatusCode, Json<AitError>)> {
            let (body, body_len) = parse_body(body)?;
            proxy_request(
                state,
                api_key,
                client_ip,
                request_id,
                body,
                body_len,
                $upstream_path,
            )
            .await
        }
    };
}

proxy_endpoint!(chat_completions, "/chat/completions");
proxy_endpoint!(completions, "/completions");
proxy_endpoint!(embeddings, "/embeddings");
proxy_endpoint!(responses, "/responses");

/// How long a caller waits to be the one running the probe, before answering
/// `false` instead.
///
/// Enormous against a healthy probe, which is one `count` against a local
/// SQLite file. Deliberately small against anything else: this route carries no
/// timeout layer, and no result it may serve is older than
/// `health_cache_secs`, the window the operator declared as how stale an answer
/// may be. Not answered inside that window means not answered, and reporting
/// anything else would be the health check hiding the failure it exists to
/// report.
///
/// What failure it reports is deliberately broader than the database. That
/// `COUNT(*)` is answered in well under a millisecond, so it is not this query
/// that can take seconds - it is the machinery around it: the four readers it
/// shares with every admin read, or the blocking pool it shares with model
/// resolution, API key authentication and `tokio::fs`. A timeout here therefore
/// reads as "this process could not answer one trivial query inside the
/// window": true of a sick database, and still true when the database is
/// healthy and Ait is the thing not keeping up. That is the honest reading of
/// `degraded`. What it cannot do is tell those two apart, so a check that needs
/// to name the database as the culprit does not belong on this endpoint.
///
/// A timed-out answer is not cached, so one slow moment costs one or two polls
/// rather than sticking for a whole window.
///
/// `tokio`'s paused clock would make the test below free, but that needs its
/// `test-util` feature, which this build does not enable; until it does, the
/// one test that crosses this bound pays two real seconds for it.
const HEALTH_PROBE_WAIT: Duration = Duration::from_secs(2);

/// Whether the database answers a query, reusing a recent answer.
///
/// The probe is cached because it runs on a blocking thread without a gate:
/// an orchestrator polling every few seconds could otherwise hold one for the
/// whole `run_blocking` deadline whenever SQLite is merely slow.
///
/// It is also single-flight, which the cache alone does not give. The cached
/// value is written only once the probe has come back, so nothing deduplicates
/// the window in between: every caller arriving while a probe runs starts
/// another. That mattered more than it looks, because `busy_timeout` only
/// bounds lock contention - a hung IO on the database file is not bounded by
/// it, so a stranded probe keeps both things it took: a thread from the pool
/// the proxy path shares, and the `Mutex<Connection>` of one of the four
/// readers `count_providers` is answered from. Neither comes back.
///
/// [`AppState::health_probe_lock`] bounds how long callers wait to be the one
/// probing, and [`AppState::health_probe_inflight`] makes sure only one probe
/// is ever on a blocking thread - including the ones whose caller already gave
/// up on them.
async fn db_is_reachable(state: &AppState) -> bool {
    let ttl = Duration::from_secs(state.config.server.health_cache_secs);
    // Read before the await and drop the guard with it: that mutex is not an
    // async one, and holding it across the probe would serialize every
    // detailed /health behind a slow database - the exact thing this cache
    // exists to avoid.
    {
        let guard = state.health_probe.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((taken_at, ok)) = *guard
            && taken_at.elapsed() < ttl
        {
            return ok;
        }
    }

    // Serializing the whole probe, not just the write. A tokio mutex because
    // the guard is held across the round trip. Callers arriving while one runs
    // wait rather than probing themselves, and the bound is what keeps that
    // from becoming a queue: see [`HEALTH_PROBE_WAIT`].
    let Ok(_probing) =
        tokio::time::timeout(HEALTH_PROBE_WAIT, state.health_probe_lock.lock()).await
    else {
        return false;
    };

    // Re-read now that we hold it: whoever ran the probe wrote its result
    // before releasing, which is the only reason waiting pays for itself.
    if let Some((taken_at, ok)) = *state.health_probe.lock().unwrap_or_else(|e| e.into_inner())
        && taken_at.elapsed() < ttl
    {
        return ok;
    }

    // The lock above cannot answer this: it is released when `run_blocking`
    // gives up, while the task - and the reader connection it holds - keeps
    // going. Starting another probe anyway would strand a second one, and with
    // four readers by default and one attempt per `health_cache_secs`, a couple
    // of minutes of a hung database is enough for no admin read to be
    // answerable at all.
    if state.health_probe_inflight.swap(true, Ordering::SeqCst) {
        // Once per stranding, not once per poll: this state ends when the task
        // returns, and for the read of the database file that strands it that
        // is never. Until then /health answers degraded on every call, with the
        // database looking healthy to everything else and nothing in the log
        // pointing at why - which is the one thing a permanently failing check
        // must never be.
        if !state.health_probe_stranded.swap(true, Ordering::SeqCst) {
            warn!(
                "[health] a probe is still on its blocking thread; /health \
                 reports degraded until it returns, and no further probe is \
                 started"
            );
        }
        return false;
    }

    // Deliberately not `db_call`: that takes the admin gate, whose five
    // permits are what the console runs on. A probe every few seconds would
    // hold all of them for the 30s `run_blocking` deadline whenever the
    // database is merely slow, turning the console's own requests into 503s.
    // A probe only needs a blocking thread, not a gate.
    let db = state.db.clone();
    let clearing = ClearProbeOnDrop {
        inflight: Arc::clone(&state.health_probe_inflight),
        stranded: Arc::clone(&state.health_probe_stranded),
    };
    let ok = matches!(
        crate::run_blocking(move || {
            let _stranded_guard = clearing;
            db.count_providers()
        })
        .await,
        Ok(Ok(_))
    );
    if let Ok(mut guard) = state.health_probe.lock() {
        *guard = Some((Instant::now(), ok));
    }
    ok
}

/// Clears what a probe leaves behind when the task leaves the blocking thread.
///
/// A `Drop` rather than a trailing `store`: a panicking query unwinds past
/// everything else in that closure, and one bad query would then leave /health
/// reporting unhealthy forever, unable to try again. Whether the query
/// returned, failed or panicked, nothing is left on the thread afterwards - and
/// the stranding warning re-arms, so the next one is reported too.
///
/// Never called while the thread is stranded, which is the point: an
/// unreachable database is reported once and then left alone, rather than once
/// per poll for as long as the check is broken.
struct ClearProbeOnDrop {
    inflight: Arc<AtomicBool>,
    stranded: Arc<AtomicBool>,
}

impl Drop for ClearProbeOnDrop {
    fn drop(&mut self) {
        self.inflight.store(false, Ordering::SeqCst);
        self.stranded.store(false, Ordering::SeqCst);
    }
}

pub async fn health(State(state): State<AppState>) -> AxumJson<serde_json::Value> {
    if state.config.server.health_detail {
        let uptime = Utc::now() - state.start_time;
        let total_secs = uptime.num_seconds().max(0) as u64;
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        let secs = total_secs % 60;

        // Also only in the detailed form: it costs a query, and the terse one
        // exists to be cheap.
        let db_ok = db_is_reachable(&state).await;

        // Still 200 when the database is unreachable. It is a single instance
        // over a local SQLite file, so an orchestrator that pulled it from
        // rotation would take the service down rather than route around it,
        // and a brief stall would cascade. Degradation here is for alerting.
        AxumJson(serde_json::json!({
            "status": if db_ok { "ok" } else { "degraded" },
            "version": env!("CARGO_PKG_VERSION"),
            "uptime": format!("{}h{}m{}s", hours, mins, secs),
            "uptime_secs": total_secs,
            "start_time": state.start_time.timestamp(),
        }))
    } else {
        AxumJson(serde_json::json!({
            "status": "ok"
        }))
    }
}

pub async fn list_models_proxy(
    State(state): State<AppState>,
    Extension(_api_key): Extension<ApiKeyContext>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<AitError>)> {
    // The list only changes when an admin edits a provider or a model, so the
    // rendered payload is reused between those edits instead of re-reading
    // SQLite on every poll.
    if let Some(data) = state.cached_model_list() {
        return Ok(Json(serde_json::json!({
            "object": "list",
            "data": data.as_ref(),
        })));
    }

    let db = state.db.clone();
    // Same gate as the model-resolution path: this endpoint queries SQLite on
    // every request, so it must not hand out one blocking thread per caller.
    let permit = acquire_gate(&state.model_list_permits).await?;
    let (models, providers) = crate::run_blocking(move || {
        let m = db.list_models()?;
        let p = db.list_providers()?;
        Ok::<_, crate::db::DbError>((m, p))
    })
    .await
    .map_err(internal_error)?
    .map_err(internal_error)?;
    drop(permit);

    // Enabled providers only, so the map doubles as the provider half of the
    // filter below. Resolution requires `m.enabled = 1 AND p.enabled = 1`
    // (db/store/models.rs), so a model whose provider is off would be listed
    // here and then 404 on use.
    let provider_names: HashMap<&str, &str> = providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();

    let data: Arc<Vec<serde_json::Value>> = Arc::new(
        models
            .into_iter()
            .filter(|m| m.enabled)
            .filter_map(|m| {
                let owned_by = provider_names.get(m.provider_id.as_str()).copied()?;
                Some(serde_json::json!({
                    "id": m.name,
                    "object": "model",
                    "created": m.created_at.timestamp(),
                    "owned_by": owned_by,
                }))
            })
            .collect(),
    );
    state.cache_model_list(data.clone());

    Ok(Json(serde_json::json!({
        "object": "list",
        "data": data.as_ref(),
    })))
}

/// Record a DLP rejection and build the error the client sees.
///
/// A blocked request never reaches an upstream, so the record carries no
/// provider or usage - it exists so the block appears in the logs beside the
/// request that triggered it rather than only in the client's error.
#[allow(clippy::too_many_arguments)]
fn dlp_rejection(
    state: &AppState,
    matched: &str,
    body: &serde_json::Value,
    api_key: &ApiKeyContext,
    client_ip: Option<IpAddr>,
    request_id: &RequestId,
    upstream_path: &str,
    elapsed_ms: i64,
) -> (StatusCode, Json<AitError>) {
    let reason = format!(
        "blocked by DLP: sensitive value '{}' matched",
        mask_sensitive_value(matched, 3, 2)
    );
    state.log_manager.log_proxy(ProxyEvent {
        timestamp: Utc::now(),
        request_id: request_id.0.clone(),
        api_key_name: api_key.name.clone(),
        model_name: body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("blocked")
            .to_string(),
        provider_name: "unknown".to_string(),
        prompt_tokens: None,
        completion_tokens: None,
        total_tokens: None,
        cached_tokens: None,
        latency_ms: elapsed_ms,
        status: "400".to_string(),
        endpoint: upstream_path.to_string(),
        is_streaming: false,
        time_to_first_token_ms: None,
        upstream_model: "blocked".to_string(),
        provider_type: "unknown".to_string(),
        response_body_size: None,
        error_message: Some(reason),
        client_ip: client_ip.map(|ip| ip.to_string()),
        upstream_request_id: None,
    });
    AitError::bad_request("request blocked by sensitive data rule").into_response()
}

pub async fn proxy_request(
    state: AppState,
    api_key: ApiKeyContext,
    client_ip: Option<IpAddr>,
    request_id: RequestId,
    body: serde_json::Value,
    body_len: usize,
    upstream_path: &str,
) -> Result<Response, (StatusCode, Json<AitError>)> {
    let start = Instant::now();

    // Matches the transport layer: `0` disables the cap entirely rather than
    // rejecting every non-empty body.
    let max_request_body = state.config.proxy.max_request_body_bytes;
    if max_request_body > 0 && body_len as u64 > max_request_body {
        return Err(AitError::bad_request("request body exceeds max allowed size").into_response());
    }

    if state.dlp.is_enabled()
        && let Some(matched) = state.dlp.scan(&body)
    {
        return Err(dlp_rejection(
            &state,
            matched,
            &body,
            &api_key,
            client_ip,
            &request_id,
            upstream_path,
            start.elapsed().as_millis() as i64,
        ));
    }

    let model_name = body.get("model").and_then(|m| m.as_str()).ok_or_else(|| {
        AitError::bad_request("Missing 'model' field in request body").into_response()
    })?;
    // After the DLP scan on purpose: a body carrying a sensitive value is
    // recorded by `dlp_rejection` even when the name is oversized, and moving
    // this O(1) check ahead of the scan would let such a body skip that row.
    if model_name.len() > MAX_MODEL_NAME_BYTES {
        return Err(AitError::bad_request(format!(
            "'model' must not exceed {MAX_MODEL_NAME_BYTES} bytes"
        ))
        .into_response());
    }

    trace!(model_name, "proxy_request: start");

    let (model, provider) = resolve_model_and_provider(&state, model_name).await?;

    trace!(
        model = model_name,
        provider = provider.name,
        "proxy_request: model resolved, elapsed={}ms",
        start.elapsed().as_millis()
    );

    if !provider.provider_type.supports_endpoint(upstream_path) {
        return Err(AitError::bad_request(format!(
            "provider type '{}' does not support endpoint '{}'",
            provider.provider_type.as_ref(),
            upstream_path
        ))
        .into_response());
    }

    let upstream = cached_upstream(&state, &provider);

    let model_name = model.name.clone();
    let provider_name = provider.name.clone();

    let stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false)
        && state.config.proxy.stream;

    let prompt_tokens = count_prompt_tokens(body_len, state.config.proxy.prompt_token_divisor);

    let request = upstream
        .build_request(
            &state.http_client,
            body,
            stream,
            &model.upstream_model,
            upstream_path,
        )
        .await
        .map_err(|e| AitError::bad_request(e).into_response())?;

    let verified_ips = ssrf::check_ssrf(
        request.url(),
        &state.config.security.ssrf_allowed_cidrs,
        &state.ssrf_dns_cache,
        &provider_name,
        state.config.server.cache_max_entries as usize,
    )
    .await?;
    // Execute against a client whose DNS is pinned to the verified IPs, so
    // the connection cannot be re-resolved to a different address between
    // check and connect (DNS rebinding).
    let pinned = ssrf::pinned_client(&state, request.url(), &verified_ips)?;

    debug!(
        "Proxying to provider '{}' for model '{}' -> upstream '{}', base_url: {}",
        provider_name,
        model_name,
        model.upstream_model,
        request.url()
    );

    let endpoint = upstream_path.to_string();
    let upstream_model = model.upstream_model.clone();
    let provider_type = provider.provider_type.as_ref().to_string();
    let client_ip_str = client_ip.map(|ip| ip.to_string());

    if stream {
        trace!(
            model = model_name,
            provider = provider_name,
            "proxy_request: -> streamed, elapsed={}ms",
            start.elapsed().as_millis()
        );
        return proxy_streamed(
            state,
            pinned,
            request,
            upstream,
            start,
            ProxyEvent {
                timestamp: Utc::now(),
                request_id: request_id.0,
                api_key_name: api_key.name.clone(),
                model_name,
                provider_name,
                prompt_tokens,
                completion_tokens: None,
                total_tokens: None,
                cached_tokens: None,
                latency_ms: 0,
                status: "200".to_string(),
                endpoint,
                is_streaming: true,
                time_to_first_token_ms: None,
                upstream_model,
                provider_type,
                response_body_size: None,
                error_message: None,
                client_ip: client_ip_str,
                upstream_request_id: None,
            },
        )
        .await
        .map(|r| r.into_response());
    }

    let log_manager = state.log_manager.clone();
    let mut guard = ProxyLogGuard::new(
        log_manager,
        ProxyEvent {
            timestamp: Utc::now(),
            request_id: request_id.0,
            api_key_name: api_key.name.clone(),
            model_name: model_name.clone(),
            provider_name: provider_name.clone(),
            prompt_tokens,
            completion_tokens: None,
            total_tokens: None,
            cached_tokens: None,
            latency_ms: 0,
            status: "pending".to_string(),
            endpoint,
            is_streaming: false,
            time_to_first_token_ms: None,
            upstream_model,
            provider_type,
            response_body_size: None,
            error_message: None,
            client_ip: client_ip_str,
            upstream_request_id: None,
        },
        start,
    );

    trace!(
        model = model_name,
        provider = provider_name,
        "proxy_request: -> non-streamed, elapsed={}ms",
        start.elapsed().as_millis()
    );

    let result = proxy_non_streamed(
        state.clone(),
        pinned,
        request,
        upstream,
        &model_name,
        &provider,
        start,
    )
    .await;

    match result {
        Ok((resp, usage, ttfb, body_size, upstream_id, status_code)) => {
            guard.event.upstream_request_id = upstream_id;
            trace!(
                model = model_name,
                provider = provider_name,
                "proxy_request: non-streamed done, ttfb={}ms, elapsed={}ms",
                ttfb,
                start.elapsed().as_millis()
            );
            guard.event.time_to_first_token_ms = Some(ttfb);
            guard.event.response_body_size = Some(body_size as i64);
            // The status the upstream answered with, so the log agrees with
            // what the client was sent.
            guard.finalize(&usage, &status_code.to_string());
            Ok(resp.into_response())
        }
        Err(e) => {
            trace!(
                model = model_name,
                provider = provider_name,
                "proxy_request: non-streamed error, elapsed={}ms",
                start.elapsed().as_millis()
            );
            guard.event.error_message = Some(
                e.1.0
                    .detail
                    .clone()
                    .unwrap_or_else(|| e.1.0.message.clone()),
            );
            guard.finalize(&UsageTokens::default(), &e.0.as_u16().to_string());
            Err(e)
        }
    }
}

/// Normal paths will be overwritten by the upstream usage precise value;
/// this fallback value is only used if the connection is interrupted.
/// `body_len` covers the whole JSON request (field names, base64 images and
/// all), so the divisor is configurable (`proxy.prompt_token_divisor`, 1-5)
/// to trim the estimate toward observed usage.
fn count_prompt_tokens(body_len: usize, divisor: u64) -> Option<i64> {
    if body_len == 0 {
        None
    } else {
        Some(body_len as i64 / divisor as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ApiKeyContext, RequestId};
    use crate::test_utils::{
        create_test_model, create_test_provider, create_test_state, create_test_state_dlp,
        create_test_state_fast_logs, mock_upstream_endless_error, mock_upstream_hanging,
        mock_upstream_redirect, mock_upstream_server, mock_upstream_sse_server,
        mock_upstream_sse_silent, mock_upstream_truncated_body, seed_provider_and_model,
        send_request, test_router,
    };
    use axum::Extension;
    use axum::http::Method;
    use bytes::Bytes;
    use std::time::Duration;

    fn api_key() -> ApiKeyContext {
        ApiKeyContext {
            name: Some("test-key".to_string()),
        }
    }

    #[tokio::test]
    async fn dlp_blocks_request_containing_sensitive_value() {
        let (state, _dir) = create_test_state_dlp(&["13800138000"]);
        let body = serde_json::json!({
            "model": "x",
            "messages": [{"role": "user", "content": "my phone is 13800138000"}]
        });
        let result = chat_completions(
            State(state),
            Extension(api_key()),
            Extension(Some("127.0.0.1".parse().unwrap())),
            Extension(RequestId("r1".to_string())),
            Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn dlp_allows_request_without_sensitive_value() {
        let (state, _dir) = create_test_state_dlp(&["13800138000"]);
        let body = serde_json::json!({
            "model": "x",
            "messages": [{"role": "user", "content": "no sensitive data here"}]
        });
        let result = chat_completions(
            State(state),
            Extension(api_key()),
            Extension(Some("127.0.0.1".parse().unwrap())),
            Extension(RequestId("r2".to_string())),
            Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        // DLP passes; the request fails later (unknown model -> 404), not at 400.
        let (status, _) = result.unwrap_err();
        assert_ne!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn dlp_request_size_limit_blocks_oversized_body() {
        let (mut state, _dir) = create_test_state_dlp(&[]);
        // Use a small limit so the test does not allocate a multi-megabyte body.
        Arc::make_mut(&mut state.config)
            .proxy
            .max_request_body_bytes = 16;
        let body = serde_json::json!({ "model": "x", "content": "x".repeat(17) });
        let result = chat_completions(
            State(state),
            Extension(api_key()),
            Extension(Some("127.0.0.1".parse().unwrap())),
            Extension(RequestId("r3".to_string())),
            Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // ── Mock upstream integration tests ──

    #[tokio::test]
    async fn proxy_non_streamed_happy_path() {
        let (state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hello"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            }),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state.clone());
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(resp.json["model"], "test-model");
        assert_eq!(resp.json["system_fingerprint"], "ait-proxy");
    }

    #[tokio::test]
    async fn proxy_non_streamed_propagates_the_upstream_status() {
        // A 2xx that is not 200 used to come back as 200, so the client could
        // not tell an accepted-but-not-completed call from a finished one.
        let (state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({"id": "chatcmpl-1", "choices": []}),
            axum::http::StatusCode::ACCEPTED,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn proxy_model_not_found_returns_404() {
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "nonexistent-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bogus_model_names_do_not_evict_resolved_models() {
        // Unknown names must land in `negative_model_cache` only: when they
        // shared `model_cache`, filling the cap with bogus names stopped
        // valid models from being cached at all.
        let (mut state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hello"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            }),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        Arc::make_mut(&mut state.config).server.cache_max_entries = 4;
        let router = test_router(state.clone());

        for i in 0..4 {
            let resp = send_request(
                &router,
                Method::POST,
                "/v1/chat/completions",
                Some(&raw_key),
                Some(serde_json::json!({
                    "model": format!("bogus-{i}"),
                    "messages": [{"role": "user", "content": "hi"}],
                })),
            )
            .await;
            assert_eq!(resp.status, axum::http::StatusCode::NOT_FOUND);
        }

        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);

        assert!(
            state.model_cache.contains_key("test-model"),
            "the resolved model must still be cached"
        );
        assert_eq!(state.model_cache.len(), 1);
        assert_eq!(state.negative_model_cache.len(), 4);
    }

    #[tokio::test]
    async fn creating_a_model_clears_its_negative_cache_entry() {
        // A name requested before it existed must not stay 404 after it is
        // created; the negative entry would outlive it by up to its TTL.
        let (state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hello"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            }),
            axum::http::StatusCode::OK,
        );
        // A UUID id: the create-model endpoint rejects anything else.
        let provider = create_test_provider(
            "550e8400-e29b-41d4-a716-446655440000",
            crate::db::ProviderType::OpenAICompat,
            &base_url,
        );
        state.db.insert_provider(provider).unwrap();
        let (_stored, raw_key) = state.db.insert_api_key("test-key", None).unwrap();
        let router = test_router(state.clone());

        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "late-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::NOT_FOUND);
        assert!(state.negative_model_cache.contains_key("late-model"));

        let created = send_request(
            &router,
            Method::POST,
            "/api/models",
            None,
            Some(serde_json::json!({
                "name": "late-model",
                "provider_id": "550e8400-e29b-41d4-a716-446655440000",
                "upstream_model": "upstream-model",
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(created.status, axum::http::StatusCode::CREATED);

        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "late-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn proxy_missing_model_field_returns_400() {
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({"messages": [{"role": "user", "content": "hi"}]})),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn proxy_oversized_model_name_returns_400() {
        // The name is used as a cache key, so it must be bounded before it
        // reaches `resolve_model_and_provider`; the body cap alone would allow
        // a multi-megabyte entry.
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "x".repeat(MAX_MODEL_NAME_BYTES + 1),
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn proxy_model_name_at_the_byte_limit_is_not_rejected() {
        // Exactly at the cap has to clear the length check: the result is the
        // 404 for an unknown model, not the 400 an off-by-one would give.
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "x".repeat(MAX_MODEL_NAME_BYTES),
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn proxy_upstream_error_returns_upstream_status() {
        let (state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({"error": "rate limited"}),
            axum::http::StatusCode::TOO_MANY_REQUESTS,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::TOO_MANY_REQUESTS);
        // The /v1 stack carries the id too: `upstream_error` goes through the
        // same `AitError::into_response` funnel as the admin errors.
        let header_id = resp
            .headers
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert_eq!(resp.json["request_id"].as_str(), header_id.as_deref());
    }

    #[tokio::test]
    async fn upstream_error_body_stays_out_of_the_request_log() {
        // The console reads `error_message` back, so it holds a fixed label
        // instead of the upstream body; that text is at trace level only.
        let (state, _dir) = create_test_state_fast_logs();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({"error": "rate limited at /srv/internal/path"}),
            axum::http::StatusCode::TOO_MANY_REQUESTS,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state.clone());
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::TOO_MANY_REQUESTS);

        let now = Utc::now().timestamp();
        let params = || crate::db::models::ProxyLogQueryParams {
            page: 1,
            per_page: 1,
            start_ts: Some(now - 60),
            end_ts: Some(now + 60),
            ..Default::default()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let logged = loop {
            let page = state.log_manager.query_proxy_logs(params()).await.unwrap();
            if !page.items.is_empty() {
                break page;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no proxy log row was written"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let message = logged.items[0].error_message.as_deref().unwrap();
        assert_eq!(message, "upstream returned 429");
    }

    #[tokio::test]
    async fn upstream_request_id_is_recorded_from_the_response() {
        let (state, _dir) = create_test_state_fast_logs();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hello"}}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state.clone());
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);

        let now = Utc::now().timestamp();
        let params = || crate::db::models::ProxyLogQueryParams {
            page: 1,
            per_page: 1,
            start_ts: Some(now - 60),
            end_ts: Some(now + 60),
            ..Default::default()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let logged = loop {
            let page = state.log_manager.query_proxy_logs(params()).await.unwrap();
            if !page.items.is_empty() {
                break page;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no proxy log row was written"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            logged.items[0].upstream_request_id.as_deref(),
            Some("chatcmpl-1")
        );
    }

    #[tokio::test]
    async fn proxy_upstream_redirect_returns_502() {
        let (state, _dir) = create_test_state();
        let base_url = mock_upstream_redirect();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn upstream_truncated_body_is_not_reported_as_too_large() {
        // A reset mid-body and an oversized body both stop the read part-way;
        // the message is the only thing that tells them apart, and the request
        // log is where it has to be right.
        let (state, _dir) = create_test_state();
        let base_url = mock_upstream_truncated_body();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_GATEWAY);
        let message = resp.json["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("interrupted"),
            "a broken body must not be reported as an oversized one: {message}"
        );
    }

    #[tokio::test]
    async fn proxy_upstream_connection_failure_returns_502() {
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn proxy_returns_408_when_upstream_never_responds() {
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config).proxy.timeout_secs = 1;
        let base_url = mock_upstream_hanging();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn proxy_stream_is_cut_at_idle_timeout() {
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config).proxy.sse_idle_timeout_secs = 1;
        let base_url = mock_upstream_sse_silent(vec![
            r#"data: {"choices":[{"delta":{"content":"hello"}}]}"#.to_string(),
        ]);
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);

        let started = Instant::now();
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(
            resp.headers.get("content-type").unwrap(),
            "text/event-stream"
        );
        // The upstream holds the socket open, so the response can only have
        // finished because the idle deadline fired - not instantly, and not
        // by waiting out the 30s connect timeout.
        assert!(elapsed >= Duration::from_secs(1), "elapsed={elapsed:?}");
        assert!(elapsed < Duration::from_secs(15), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn streamed_upstream_error_body_is_capped() {
        // The error branch of the streaming path read the body with
        // `response.text()`, which has no size cap: an upstream that answered
        // an error with a body that never ended was read in full.
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config)
            .proxy
            .max_response_body_bytes = 64 * 1024;
        // Short, so an uncapped read is visible as a timeout rather than as a
        // test that hangs for the default 300s.
        Arc::make_mut(&mut state.config).proxy.timeout_secs = 2;
        let base_url = mock_upstream_endless_error(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            &"x".repeat(64 * 1024),
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);

        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;

        // The upstream's own status, not the 408 an uncapped read ends on -
        // the body never ends, so an uncapped read can only come back through
        // the deadline. Asserting on elapsed time instead would race the
        // timeout on a loaded runner rather than fail cleanly.
        assert_eq!(resp.status, axum::http::StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn stream_disabled_overrides_the_client_stream_flag() {
        // With `proxy.stream` off the client's `"stream": true` has to be
        // overridden: left alone, the upstream streams while this side reads a
        // single JSON body and returns SSE under an `application/json` type.
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config).proxy.stream = false;
        let (base_url, captured) = mock_upstream_server(
            serde_json::json!({"id": "chatcmpl-1", "choices": []}),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);

        let sent = captured.lock().unwrap();
        assert_eq!(sent[0].body["stream"], serde_json::Value::Bool(false));
        assert!(
            sent[0].body.get("stream_options").is_none(),
            "a non-streamed request must not ask for usage in the stream"
        );
    }

    #[tokio::test]
    async fn proxy_streamed_happy_path() {
        let (state, _dir) = create_test_state();
        let base_url = mock_upstream_sse_server(vec![
            r#"data: {"choices":[{"delta":{"content":"hello"}}]}"#.to_string(),
            r#"data: {"choices":[{"delta":{"content":" world"}}]}"#.to_string(),
        ]);
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(
            resp.headers.get("content-type").unwrap(),
            "text/event-stream"
        );
    }

    #[tokio::test]
    async fn list_models_proxy_returns_enabled_models() {
        let (state, _dir) = create_test_state();
        seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(&router, Method::GET, "/v1/models", None, None).await;
        assert_eq!(resp.status, axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn list_models_proxy_with_key_returns_enabled_models() {
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(&router, Method::GET, "/v1/models", Some(&raw_key), None).await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        let data = resp.json["data"]
            .as_array()
            .expect("data should be an array");
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "test-model");
        assert_eq!(data[0]["object"], "model");
    }

    #[tokio::test]
    async fn list_models_proxy_omits_models_of_a_disabled_provider() {
        // Listing such a model advertises one that 404s on use, and leaks the
        // disabled provider's name as `owned_by`.
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let mut disabled = create_test_provider(
            "disabled-provider",
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
        );
        disabled.enabled = false;
        state.db.insert_provider(disabled).unwrap();
        state
            .db
            .insert_model(create_test_model("orphan-model", "disabled-provider"))
            .unwrap();

        let router = test_router(state);
        let resp = send_request(&router, Method::GET, "/v1/models", Some(&raw_key), None).await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        let ids: Vec<_> = resp.json["data"]
            .as_array()
            .expect("data should be an array")
            .iter()
            .map(|m| m["id"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(ids, vec!["test-model"]);
    }

    #[tokio::test]
    async fn list_models_proxy_rebuilds_its_cache_when_a_model_changes() {
        let (state, _dir) = create_test_state();
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state.clone());

        assert!(state.cached_model_list().is_none());
        let resp = send_request(&router, Method::GET, "/v1/models", Some(&raw_key), None).await;
        assert_eq!(resp.json["data"].as_array().unwrap().len(), 1);
        assert!(state.cached_model_list().is_some());

        // The delete goes through the admin API, which has to drop the cached
        // list; otherwise the next proxy call would still serve the old row.
        let deleted = send_request(
            &router,
            Method::DELETE,
            "/api/models/test-model",
            None,
            None,
        )
        .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert!(state.cached_model_list().is_none());

        let resp = send_request(&router, Method::GET, "/v1/models", Some(&raw_key), None).await;
        assert!(resp.json["data"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn health_returns_ok_status() {
        let (state, _dir) = create_test_state();
        let router = test_router(state);
        let resp = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(resp.json["status"], "ok");
    }

    #[tokio::test]
    async fn health_detail_returns_version_and_uptime() {
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config).server.health_detail = true;
        let router = test_router(state);
        let resp = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(resp.json["status"], "ok");
        assert!(resp.json.get("version").is_some());
        assert!(resp.json.get("uptime_secs").is_some());
    }

    #[tokio::test]
    async fn health_detail_reuses_the_cached_database_probe() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 300;
        }
        let router = test_router(state.clone());

        let first = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(first.status, axum::http::StatusCode::OK);
        assert_eq!(first.json["status"], "ok");
        let taken_at = *state.health_probe.lock().unwrap();
        assert!(taken_at.is_some(), "the first probe must be recorded");

        // The cache is still well inside its 300s window, so the second call
        // must not re-probe: an unchanged timestamp is the only thing that
        // distinguishes a hit from a fresh probe that happens to agree.
        let second = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(second.status, axum::http::StatusCode::OK);
        assert_eq!(second.json["status"], "ok");
        let after_second = *state.health_probe.lock().unwrap();
        assert_eq!(after_second, taken_at);
    }

    #[tokio::test]
    async fn health_detail_reprobes_once_the_cache_expires() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 5;
        }
        // An entry far outside the 5s window, and a stored `false` so the
        // answer can only come from a fresh probe rather than from the seed.
        *state.health_probe.lock().unwrap() =
            Some((Instant::now() - Duration::from_secs(3600), false));
        let router = test_router(state.clone());

        let resp = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(resp.json["status"], "ok");
        let (_, ok) = state.health_probe.lock().unwrap().expect("re-probed");
        assert!(ok, "the stale entry must not be served");
    }

    #[tokio::test]
    async fn health_detail_reports_degraded_from_a_cached_failure() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 300;
        }
        // What a probe that ran while the database was down leaves behind.
        let seeded = (Instant::now(), false);
        *state.health_probe.lock().unwrap() = Some(seeded);
        let router = test_router(state.clone());

        let resp = send_request(&router, Method::GET, "/health", None, None).await;
        assert_eq!(resp.status, axum::http::StatusCode::OK);
        assert_eq!(resp.json["status"], "degraded");
        assert_eq!(*state.health_probe.lock().unwrap(), Some(seeded));
    }

    #[tokio::test]
    async fn a_concurrent_health_check_waits_rather_than_probing_again() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 5;
        }
        // Hold the lock the way the probe does: whoever has it is the caller
        // that runs the database query, everyone else is meant to wait.
        let probing = state.health_probe_lock.lock().await;
        let racing_state = state.clone();
        let racing = tokio::spawn(async move { db_is_reachable(&racing_state).await });

        // Well inside `HEALTH_PROBE_WAIT`, so this caller owes an answer to
        // nobody and has nothing to answer from either: it must still be
        // waiting. Far longer than this query takes - SQLite answers it in
        // well under a millisecond - so a second probe would have finished and
        // written the cache by now if starting one were possible.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !racing.is_finished(),
            "a caller arriving while a probe runs must not start another"
        );
        assert!(
            state.health_probe.lock().unwrap().is_none(),
            "nothing may be cached until the running probe reports"
        );

        drop(probing);
        assert!(racing.await.expect("the waiting caller must not panic"));
    }

    /// The bound on that wait. This is the only test that pays real wall-clock
    /// time for it - see the note beside [`HEALTH_PROBE_WAIT`] about why the
    /// cheap version is unavailable here.
    #[tokio::test]
    async fn an_unanswered_probe_is_reported_as_unreachable() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 5;
        }
        // Expired, and previously healthy: exactly the state in which answering
        // "ok" would be health check telling a lie to keep the page green.
        *state.health_probe.lock().unwrap() =
            Some((Instant::now() - Duration::from_secs(3600), true));

        let probing = state.health_probe_lock.lock().await;
        let racing_state = state.clone();
        let racing = tokio::spawn(async move { db_is_reachable(&racing_state).await });

        tokio::time::sleep(HEALTH_PROBE_WAIT + Duration::from_millis(200)).await;
        drop(probing);
        assert!(
            racing.is_finished(),
            "a caller must not queue behind a probe that never reports"
        );
        assert!(!racing.await.expect("the caller must not panic"));
    }

    /// The case the lock cannot catch: it has already been released, because
    /// `run_blocking` gave up on the probe - but the task is still holding a
    /// reader, and a second one would strand another.
    #[tokio::test]
    async fn a_stranded_probe_is_not_joined_by_another() {
        let (mut state, _dir) = create_test_state();
        {
            let config = Arc::make_mut(&mut state.config);
            config.server.health_detail = true;
            config.server.health_cache_secs = 5;
        }
        let expired = (Instant::now() - Duration::from_secs(3600), true);
        *state.health_probe.lock().unwrap() = Some(expired);
        state.health_probe_inflight.store(true, Ordering::SeqCst);

        assert!(
            !db_is_reachable(&state).await,
            "with no way to probe, the only honest answer is unreachable"
        );
        assert_eq!(
            *state.health_probe.lock().unwrap(),
            Some(expired),
            "no probe ran, so no result was recorded"
        );
        assert!(
            state.health_probe_stranded.load(Ordering::SeqCst),
            "the stranding has to be logged, or a permanently failing \
             /health would say nothing at all"
        );

        // The check is polled far more often than it changes state, so the
        // second caller has to stay quiet about the same stranding.
        assert!(!db_is_reachable(&state).await);
        assert!(state.health_probe_stranded.load(Ordering::SeqCst));
    }

    /// The one-shot log has to re-arm, or a second stranding - after the first
    /// stranded task finally came back - would pass unreported too.
    #[test]
    fn returning_from_a_probe_re_arms_the_stranding_warning() {
        let (state, _dir) = create_test_state();
        state.health_probe_inflight.store(true, Ordering::SeqCst);
        state.health_probe_stranded.store(true, Ordering::SeqCst);
        drop(ClearProbeOnDrop {
            inflight: Arc::clone(&state.health_probe_inflight),
            stranded: Arc::clone(&state.health_probe_stranded),
        });
        assert!(!state.health_probe_inflight.load(Ordering::SeqCst));
        assert!(
            !state.health_probe_stranded.load(Ordering::SeqCst),
            "the next stranding must be reported too"
        );
    }

    /// Why it is cleared by `Drop` and not by a trailing `store`: a panicking
    /// query unwinds past the rest of that closure, which would leave /health
    /// permanently degraded and unable to try again.
    #[test]
    fn a_panicking_probe_still_clears_the_flag() {
        let inflight = Arc::new(AtomicBool::new(true));
        let stranded = Arc::new(AtomicBool::new(true));
        let in_thetask = Arc::clone(&inflight);
        let stranded_in_the_task = Arc::clone(&stranded);
        let outcome = std::panic::catch_unwind(move || {
            let _guard = ClearProbeOnDrop {
                inflight: in_thetask,
                stranded: stranded_in_the_task,
            };
            panic!("the query failed");
        });
        assert!(outcome.is_err(), "the closure must actually unwind");
        assert!(!inflight.load(Ordering::SeqCst));
        assert!(!stranded.load(Ordering::SeqCst));
    }

    /// The other side of that flag: it has to come back down, or one stranded
    /// probe would turn the check off permanently.
    #[tokio::test]
    async fn a_finished_probe_clears_the_way_for_the_next_one() {
        let (state, _dir) = create_test_state();
        assert!(db_is_reachable(&state).await, "a healthy database answers");
        assert!(
            !state.health_probe_inflight.load(Ordering::SeqCst),
            "the flag must not outlive the task it describes"
        );
        assert!(state.health_probe.lock().unwrap().is_some());

        // And the next call is answered from the cache that wrote, so nothing
        // ran again to clear anything.
        assert!(db_is_reachable(&state).await);
    }

    #[tokio::test]
    async fn oversized_request_body_is_rejected_with_413() {
        // `DefaultBodyLimit` sits above the handler on /v1, so an oversized body
        // is answered 413 without reaching `proxy_request` - the 400 branch
        // there is only reachable when the handler is called directly. Nothing
        // pinned this status code down before.
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config)
            .proxy
            .max_request_body_bytes = 64;
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "x".repeat(256)}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn oversized_upstream_response_returns_502_not_400() {
        // The config example used to promise 400; an over-cap response body is a
        // gateway failure and is answered 502.
        let (mut state, _dir) = create_test_state();
        Arc::make_mut(&mut state.config)
            .proxy
            .max_response_body_bytes = 128;
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [],
                "pad": "x".repeat(1024),
            }),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let resp = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "hi"}],
            })),
        )
        .await;
        assert_eq!(resp.status, axum::http::StatusCode::BAD_GATEWAY);
        assert!(
            resp.json["message"]
                .as_str()
                .unwrap_or_default()
                .contains("too large"),
            "unexpected message: {}",
            resp.json["message"]
        );
    }

    #[tokio::test]
    async fn proxy_cache_hit_serves_second_request() {
        let (state, _dir) = create_test_state();
        let (base_url, _captured) = mock_upstream_server(
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hello"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            }),
            axum::http::StatusCode::OK,
        );
        let raw_key = seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            &base_url,
            "test-model",
        );
        let router = test_router(state);
        let body = serde_json::json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let resp1 = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(body.clone()),
        )
        .await;
        assert_eq!(resp1.status, axum::http::StatusCode::OK);
        let resp2 = send_request(
            &router,
            Method::POST,
            "/v1/chat/completions",
            Some(&raw_key),
            Some(body),
        )
        .await;
        assert_eq!(resp2.status, axum::http::StatusCode::OK);
    }

    #[test]
    fn count_prompt_tokens_estimates_from_body_len() {
        assert_eq!(count_prompt_tokens(0, 3), None);
        assert_eq!(count_prompt_tokens(99, 3), Some(33));
        assert_eq!(count_prompt_tokens(100, 3), Some(33));
    }

    #[test]
    fn count_prompt_tokens_divisor_scales_estimate() {
        assert_eq!(count_prompt_tokens(100, 1), Some(100));
        assert_eq!(count_prompt_tokens(100, 5), Some(20));
    }
}
