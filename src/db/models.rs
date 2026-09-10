use chrono::serde::{ts_seconds, ts_seconds_option};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;

pub use crate::utils::mask_api_key;

#[derive(Clone, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub provider_type: ProviderType,
    pub base_url: String,
    pub api_key: Option<String>,
    pub enabled: bool,
    #[serde(with = "ts_seconds")]
    pub created_at: DateTime<chrono::Utc>,
    #[serde(with = "ts_seconds")]
    pub updated_at: DateTime<chrono::Utc>,
}

impl std::fmt::Debug for Provider {
    /// The same mask the admin API answers with, rather than a redaction of its
    /// own. `Provider` is cloned into the model and provider caches, so a stray
    /// `{:?}` in a log line is how a live upstream credential used to reach
    /// them; the prefix and suffix are what let an operator tell two providers
    /// apart without the key. Two renderings of the same field that disagree is
    /// how a mask ends up being trusted further than it deserves.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("provider_type", &self.provider_type)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_deref().map(mask_api_key))
            .field("enabled", &self.enabled)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(
    Default,
    Debug,
    Clone,
    Serialize,
    Deserialize,
    PartialEq,
    strum::AsRefStr,
    strum::EnumMessage,
    strum::EnumIter,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ProviderType {
    #[default]
    #[serde(rename = "openai_compat")]
    #[strum(serialize = "openai_compat", message = "OpenAI Compatible")]
    OpenAICompat,
    #[serde(rename = "deepseek")]
    #[strum(serialize = "deepseek", message = "DeepSeek")]
    DeepSeek,
    #[strum(message = "Zhipu")]
    Zhipu,
    #[strum(message = "Ollama")]
    Ollama,
    #[strum(message = "llama.cpp")]
    Llamacpp,
}

impl ProviderType {
    pub fn to_db(&self) -> &str {
        self.as_ref()
    }

    pub fn from_db(s: &str) -> Self {
        s.parse().unwrap_or_default()
    }

    pub fn supports_endpoint(&self, path: &str) -> bool {
        match self {
            Self::DeepSeek => matches!(path, "/chat/completions" | "/responses"),
            Self::Zhipu => matches!(path, "/chat/completions" | "/embeddings"),
            _ => matches!(
                path,
                "/chat/completions" | "/completions" | "/embeddings" | "/responses"
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub provider_id: String,
    pub upstream_model: String,
    pub enabled: bool,
    #[serde(with = "ts_seconds")]
    pub created_at: DateTime<chrono::Utc>,
    #[serde(with = "ts_seconds")]
    pub updated_at: DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApiKey {
    pub id: String,
    pub key: String,
    pub display: String,
    pub name: String,
    #[serde(with = "ts_seconds")]
    pub created_at: DateTime<chrono::Utc>,
    #[serde(with = "ts_seconds")]
    pub updated_at: DateTime<chrono::Utc>,
    pub enabled: bool,
    #[serde(
        default,
        with = "ts_seconds_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<DateTime<chrono::Utc>>,
}

impl ApiKey {
    pub fn masked(&self) -> String {
        self.display.clone()
    }
}

/// Partial update patch for a provider: `None` fields are left unchanged.
#[derive(Debug, Clone, Default)]
pub struct ProviderUpdate {
    pub id: String,
    pub name: Option<String>,
    pub provider_type: Option<ProviderType>,
    pub base_url: Option<String>,
    /// `None` keeps the stored value, `Some("")` clears it.
    pub api_key: Option<String>,
    pub enabled: Option<bool>,
}

/// Partial update patch for a model: `None` fields are left unchanged.
#[derive(Debug, Clone, Default)]
pub struct ModelUpdate {
    pub name: String,
    pub provider_id: Option<String>,
    pub upstream_model: Option<String>,
    pub enabled: Option<bool>,
}

/// Partial update patch for an API key: `None` fields are left unchanged.
#[derive(Debug, Clone, Default)]
pub struct ApiKeyUpdate {
    pub id: String,
    pub name: Option<String>,
    pub enabled: Option<bool>,
    /// `None` keeps the stored value, `Some(dt)` with `dt.timestamp() == 0` clears it.
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    #[serde(
        default,
        with = "ts_seconds_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<DateTime<chrono::Utc>>,
    #[serde(with = "ts_seconds")]
    pub created_at: DateTime<chrono::Utc>,
}

/// Identity of the API key used for a proxy request. Injected by the proxy
/// auth middleware so handlers can record which key served a request.
#[derive(Debug, Clone)]
pub struct ApiKeyContext {
    pub name: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct AccessEvent {
    pub timestamp: DateTime<Utc>,
    pub request_id: String,
    pub method: String,
    pub path: String,
    pub status: i32,
    pub latency_ms: i64,
    pub client_ip: Option<String>,
}

/// A proxied request as it is written to the log.
///
/// [`From<ProxyEvent> for ProxyLogEntryResponse`] is what keeps this aligned
/// with what the console reads back; see that impl before adding a field. A new
/// field also needs a DuckDB column, or it is never persisted.
#[derive(Clone, Serialize)]
pub struct ProxyEvent {
    pub timestamp: DateTime<Utc>,
    pub request_id: String,
    pub api_key_name: Option<String>,
    pub model_name: String,
    pub provider_name: String,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub latency_ms: i64,
    pub status: String,
    pub endpoint: String,
    pub is_streaming: bool,
    pub time_to_first_token_ms: Option<i64>,
    pub upstream_model: String,
    pub provider_type: String,
    pub response_body_size: Option<i64>,
    pub error_message: Option<String>,
    pub client_ip: Option<String>,
    /// Id the upstream assigned to this request, when it reports one. Quoting
    /// it back is what makes a question about one call answerable on the
    /// provider's side.
    pub upstream_request_id: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct AuditEvent {
    pub timestamp: DateTime<Utc>,
    pub request_id: String,
    pub action: String,
    pub resource: String,
    pub resource_id: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketEntry {
    pub timestamp: i64,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDistEntry {
    pub model: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenDistEntry {
    pub category: String,
    pub count: u64,
}

/// All analytics aggregates the console overview needs, produced by a single
/// analytics-worker round trip instead of one request per metric.
#[derive(Debug, Clone, Serialize, Default)]
pub struct OverviewMetrics {
    pub total_requests: u64,
    pub total_tokens: u64,
    pub request_buckets: Vec<BucketEntry>,
    pub token_buckets: Vec<BucketEntry>,
    pub model_dist: Vec<ModelDistEntry>,
    pub token_dist: Vec<TokenDistEntry>,
}

/// One proxy log row as the console reads it. Mirrors [`ProxyEvent`] field for
/// field, except that `timestamp` is epoch seconds here; converting between the
/// two is what keeps them from drifting apart.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ProxyLogEntryResponse {
    pub timestamp: i64,
    pub api_key_name: Option<String>,
    pub model_name: String,
    pub provider_name: String,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub latency_ms: i64,
    pub status: String,
    pub endpoint: String,
    pub is_streaming: bool,
    pub time_to_first_token_ms: Option<i64>,
    pub upstream_model: String,
    pub provider_type: String,
    pub response_body_size: Option<i64>,
    pub error_message: Option<String>,
    pub client_ip: Option<String>,
    /// Correlation id (from `x-request-id`); unique per request, usable as a
    /// stable row key on the client.
    pub request_id: String,
    pub upstream_request_id: Option<String>,
}

/// The console reads back the record the proxy wrote, so the two shapes are
/// the same thing at different stages.
///
/// The conversion is the point: a field added to one side and not the other
/// fails to build here, instead of being written to the log and then quietly
/// missing from the UI (or vice versa).
impl From<ProxyEvent> for ProxyLogEntryResponse {
    fn from(event: ProxyEvent) -> Self {
        Self {
            timestamp: event.timestamp.timestamp(),
            api_key_name: event.api_key_name,
            model_name: event.model_name,
            provider_name: event.provider_name,
            prompt_tokens: event.prompt_tokens,
            completion_tokens: event.completion_tokens,
            total_tokens: event.total_tokens,
            cached_tokens: event.cached_tokens,
            latency_ms: event.latency_ms,
            status: event.status,
            endpoint: event.endpoint,
            is_streaming: event.is_streaming,
            time_to_first_token_ms: event.time_to_first_token_ms,
            upstream_model: event.upstream_model,
            provider_type: event.provider_type,
            response_body_size: event.response_body_size,
            error_message: event.error_message,
            client_ip: event.client_ip,
            request_id: event.request_id,
            upstream_request_id: event.upstream_request_id,
        }
    }
}

#[derive(Serialize)]
pub struct PaginatedResponse<T: Serialize> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

/// Largest page the log list will return.
pub(crate) const MAX_LOG_PER_PAGE: u64 = 100;

/// Upper bound on the rows an OFFSET scan may skip.
///
/// `LIMIT ? OFFSET ?` still materializes every skipped row - measured at
/// ~0.9s per 1M rows with DuckDB itself unoptimized - so an unbounded page
/// request is a cheap way to pin an analytics worker and delay a concurrent
/// `/api/stats` past its timeout. Older rows stay reachable through the date
/// filters. Offsets are kept rather than keyset cursors because the logs UI
/// needs page numbers and a total count, so this cap is what bounds the scan.
pub(crate) const MAX_LOG_OFFSET_ROWS: u64 = 100_000;

#[derive(Default)]
pub struct ProxyLogQueryParams {
    pub page: u64,
    pub per_page: u64,
    pub start_ts: Option<i64>,
    pub end_ts: Option<i64>,
    pub model_name: Option<String>,
    pub provider_name: Option<String>,
    pub status: Option<String>,
    pub api_key_name: Option<String>,
    pub endpoint: Option<String>,
    pub is_streaming: Option<bool>,
    pub upstream_model: Option<String>,
    pub provider_type: Option<String>,
    pub client_ip: Option<String>,
}

pub struct ProxyLogQueryResult {
    pub items: Vec<ProxyLogEntryResponse>,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct RequestId(pub String);

#[derive(Clone)]
pub enum LogEvent {
    Access(AccessEvent),
    Proxy(Box<ProxyEvent>),
    Audit(AuditEvent),
    Shutdown,
}

/// Hand a worker a shutdown event over its bounded channel, retrying while the
/// channel is full.
///
/// Returns false when the signal did not get through, so the caller knows not
/// to join a worker that still thinks it is running - joining one that never
/// heard would hang shutdown. The retry is bounded for the same reason the
/// channel is: nothing on the log path may block indefinitely.
///
/// `tag` is only there to name the sink in the warning, both sinks sharing
/// this being the point.
pub(crate) fn send_shutdown(sender: &mpsc::SyncSender<LogEvent>, tag: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match sender.try_send(LogEvent::Shutdown) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
            Err(mpsc::TrySendError::Full(_)) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(mpsc::TrySendError::Full(_)) => {
                warn!("[{tag}] shutdown signal not delivered; worker left running");
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_with_key(key: &str) -> Provider {
        Provider {
            id: "p1".to_string(),
            name: "openai".to_string(),
            provider_type: ProviderType::OpenAICompat,
            base_url: "https://api.example.com".to_string(),
            api_key: Some(key.to_string()),
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn provider_debug_redacts_api_key() {
        let provider = provider_with_key("sk-super-secret-value");
        let rendered = format!("{provider:?}");
        assert!(
            !rendered.contains("super-secret"),
            "api_key leaked into Debug output: {rendered}"
        );
        assert!(
            rendered.contains(&mask_api_key("sk-super-secret-value")),
            "Debug must render the key the way the admin API does: {rendered}"
        );
    }

    #[test]
    fn provider_debug_keeps_other_fields() {
        // The mask must not swallow the fields that make the output useful.
        let rendered = format!("{:?}", provider_with_key("sk-abc"));
        assert!(rendered.contains("openai"));
        assert!(rendered.contains("https://api.example.com"));
        assert!(rendered.contains("OpenAICompat"));
    }

    #[test]
    fn provider_debug_without_key_shows_none() {
        let mut provider = provider_with_key("sk-abc");
        provider.api_key = None;
        assert!(format!("{provider:?}").contains("api_key: None"));
    }

    #[test]
    fn deepseek_supports_chat_and_responses_endpoints() {
        let t = ProviderType::DeepSeek;
        assert!(t.supports_endpoint("/chat/completions"));
        assert!(t.supports_endpoint("/responses"));
        assert!(!t.supports_endpoint("/completions"));
        assert!(!t.supports_endpoint("/embeddings"));
    }

    #[test]
    fn openai_compat_supports_all_endpoints() {
        let t = ProviderType::OpenAICompat;
        for path in [
            "/chat/completions",
            "/completions",
            "/embeddings",
            "/responses",
        ] {
            assert!(t.supports_endpoint(path), "{path} should be allowed");
        }
    }

    #[test]
    fn proxy_log_entry_response_covers_every_event_field() {
        // The conversion is the coupling that keeps the two shapes aligned;
        // this asserts it maps rather than drops anything.
        let event = crate::test_utils::make_proxy_event("gpt-4", "success", 7);
        let response = ProxyLogEntryResponse::from(event.clone());
        assert_eq!(response.timestamp, event.timestamp.timestamp());
        assert_eq!(response.request_id, event.request_id);
        assert_eq!(response.model_name, event.model_name);

        let keys = |value: serde_json::Value| {
            let mut keys: Vec<String> = value
                .as_object()
                .unwrap()
                .keys()
                .map(|k| k.to_string())
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(
            keys(serde_json::to_value(&event).unwrap()),
            keys(serde_json::to_value(&response).unwrap())
        );
    }
}
