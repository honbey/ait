pub mod llamacpp;
pub mod ollama;
pub mod openai_compat;

pub use llamacpp::LlamacppProvider;
pub use ollama::OllamaProvider;
pub use openai_compat::OpenAICompatProvider;

use crate::db::{Provider, ProviderType};
use reqwest::Client;
use std::sync::Arc;

pub fn inject_default_shadow(val: &mut serde_json::Value, model_name: &str) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert("model".to_string(), serde_json::json!(model_name));
        obj.insert(
            "system_fingerprint".to_string(),
            serde_json::json!("ait-proxy"),
        );
    }
}

#[async_trait::async_trait]
pub trait UpstreamProvider: Send + Sync {
    /// The shared client, base URL and auth header the provider is built on.
    fn core(&self) -> &ProviderCore;

    /// Every provider so far sends the same OpenAI-shaped request, so this is
    /// the default; one that needs a different body or path overrides it.
    async fn build_request(
        &self,
        _client: &Client,
        body: serde_json::Value,
        stream: bool,
        upstream_model: &str,
        upstream_path: &str,
    ) -> Result<reqwest::Request, String> {
        self.core()
            .finalize_request(body, stream, upstream_model, upstream_path)
    }

    /// The transformed response as a `Value`, or `None` when the body is not
    /// JSON.
    ///
    /// This, not [`UpstreamProvider::transform_response`], is what a provider
    /// overrides: a caller that also needs a field out of the payload (the
    /// non-streamed path reads `usage`) can then read it off this `Value`
    /// instead of parsing the serialized form a second time.
    fn transform_value(&self, body: &[u8], model_name: &str) -> Option<serde_json::Value> {
        transform_with(body, model_name, |_| {})
    }

    fn transform_response(&self, body: &[u8], model_name: &str) -> Vec<u8> {
        match self.transform_value(body, model_name) {
            Some(val) => serde_json::to_vec(&val).unwrap_or_else(|_| body.to_vec()),
            None => body.to_vec(),
        }
    }
}

/// Parse a response, stamp the shadow fields and apply a provider-specific
/// rewrite. `None` when the body is not JSON, so the caller falls back to the
/// bytes upstream sent and a rewrite can never turn a good response into an
/// error.
fn transform_with(
    body: &[u8],
    model_name: &str,
    rewrite: impl FnOnce(&mut serde_json::Value),
) -> Option<serde_json::Value> {
    let mut val = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    inject_default_shadow(&mut val, model_name);
    rewrite(&mut val);
    Some(val)
}

pub struct ProviderCore {
    provider: Provider,
    auth_header_value: Option<String>,
    client: Client,
}

impl ProviderCore {
    pub fn new(provider: &Provider, client: Client) -> Self {
        let auth_header_value = provider.api_key.as_ref().map(|k| format!("Bearer {}", k));
        Self {
            provider: provider.clone(),
            auth_header_value,
            client,
        }
    }

    pub fn upstream_url(&self, path: &str) -> String {
        let base = self.provider.base_url.trim_end_matches('/');
        format!("{}{}", base, path)
    }

    pub fn apply_auth_header(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref value) = self.auth_header_value {
            builder.header("Authorization", value.as_str())
        } else {
            builder
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn finalize_request(
        &self,
        mut body: serde_json::Value,
        stream: bool,
        upstream_model: &str,
        upstream_path: &str,
    ) -> Result<reqwest::Request, String> {
        if body.get("model").and_then(|m| m.as_str()).is_some() {
            body["model"] = serde_json::json!(upstream_model);
        }

        // Written whether streaming is on or off: with `proxy.stream` disabled
        // the client's own `"stream": true` has to be overridden, or the
        // upstream streams while this side reads one JSON body and hands the
        // client an SSE payload under an `application/json` content type.
        //
        // Not a silent skip on a non-object body: an array or a scalar would
        // reach the upstream unchanged, carrying a `model` that was never
        // remapped and a `stream` flag that was never decided. `proxy_request`
        // rejects those before this point, so anything arriving here is a new
        // caller worth failing loudly.
        let Some(fields) = body.as_object_mut() else {
            return Err("request body must be a JSON object".to_string());
        };
        fields.insert("stream".to_string(), serde_json::Value::Bool(stream));
        if stream {
            // stream_options is a chat.completions-only parameter; the
            // Responses API reports usage in its terminal SSE event.
            if upstream_path != "/responses" {
                fields.insert(
                    "stream_options".to_string(),
                    serde_json::json!({"include_usage": true}),
                );
            }
        } else {
            fields.remove("stream_options");
        }

        let body_bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        self.apply_auth_header(
            self.client()
                .post(self.upstream_url(upstream_path))
                .header("Content-Type", "application/json")
                .body(body_bytes),
        )
        .build()
        .map_err(|e| e.to_string())
    }
}

pub fn create_provider(provider: &Provider, http_client: Client) -> Arc<dyn UpstreamProvider> {
    let core = ProviderCore::new(provider, http_client);
    match provider.provider_type {
        ProviderType::Ollama => Arc::new(OllamaProvider::new(core)),
        ProviderType::Llamacpp => Arc::new(LlamacppProvider::new(core)),
        // DeepSeek and Zhipu speak the OpenAI wire format. They are listed
        // instead of a `_` arm so adding a provider type breaks the build
        // rather than silently falling back to the OpenAI client.
        ProviderType::OpenAICompat | ProviderType::DeepSeek | ProviderType::Zhipu => {
            Arc::new(OpenAICompatProvider::new(core))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::create_test_provider;

    // ── inject_default_shadow ──

    #[test]
    fn inject_default_shadow_sets_model_and_fingerprint() {
        let mut val = serde_json::json!({"choices": []});
        inject_default_shadow(&mut val, "gpt-4");
        assert_eq!(val["model"], "gpt-4");
        assert_eq!(val["system_fingerprint"], "ait-proxy");
    }

    #[test]
    fn inject_default_shadow_noop_on_non_object() {
        let mut val = serde_json::json!([1, 2, 3]);
        inject_default_shadow(&mut val, "gpt-4");
        assert_eq!(val, serde_json::json!([1, 2, 3]));
    }

    // ── transform_response (default impl) ──

    struct BareProvider {
        core: ProviderCore,
    }

    impl UpstreamProvider for BareProvider {
        fn core(&self) -> &ProviderCore {
            &self.core
        }
    }

    #[test]
    fn transform_response_injects_shadow_on_valid_json() {
        let provider = BareProvider {
            core: crate::test_utils::test_provider_core(),
        };
        let input = br#"{"choices":[{"message":"hi"}]}"#;
        let output = provider.transform_response(input, "my-model");
        let val: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(val["model"], "my-model");
        assert_eq!(val["system_fingerprint"], "ait-proxy");
    }

    #[test]
    fn transform_response_passes_through_invalid_json() {
        let provider = BareProvider {
            core: crate::test_utils::test_provider_core(),
        };
        let input = b"not json at all";
        let output = provider.transform_response(input, "my-model");
        assert_eq!(output, input);
    }

    #[test]
    fn transform_value_returns_none_on_invalid_json() {
        let provider = BareProvider {
            core: crate::test_utils::test_provider_core(),
        };
        assert!(
            provider
                .transform_value(b"not json at all", "my-model")
                .is_none()
        );
    }

    #[test]
    fn transform_response_serializes_an_overridden_transform_value() {
        // The SSE path calls transform_response per event, so a provider that
        // only overrides transform_value must still get its rewrite there.
        let provider = OllamaProvider::new(crate::test_utils::test_provider_core());
        let input = br#"{"choices":[{"delta":{"reasoning":"why"}}]}"#;
        let output = provider.transform_response(input, "my-model");
        let val: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(val["choices"][0]["delta"]["reasoning_content"], "why");
        assert!(val["choices"][0]["delta"].get("reasoning").is_none());
        assert_eq!(val["model"], "my-model");
    }

    // ── ProviderCore ──

    #[test]
    fn provider_core_upstream_url_strips_trailing_slash() {
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080/");
        let core = ProviderCore::new(&provider, Client::new());
        assert_eq!(
            core.upstream_url("/chat/completions"),
            "http://127.0.0.1:8080/chat/completions"
        );
    }

    #[test]
    fn provider_core_finalize_request_sets_stream_options() {
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        let core = ProviderCore::new(&provider, Client::new());
        let body = serde_json::json!({"model": "gpt-4", "messages": []});
        let request = core
            .finalize_request(body, true, "gpt-4", "/chat/completions")
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::POST);
        assert!(request.url().as_str().ends_with("/chat/completions"));
        let body_bytes = request.body().unwrap().as_bytes().unwrap();
        let body_val: serde_json::Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_val["stream"], true);
        assert_eq!(body_val["stream_options"]["include_usage"], true);
        assert_eq!(body_val["model"], "gpt-4");
    }

    #[test]
    fn provider_core_finalize_request_omits_stream_options_for_responses() {
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        let core = ProviderCore::new(&provider, Client::new());
        let body = serde_json::json!({"model": "gpt-4", "input": "hello"});
        let request = core
            .finalize_request(body, true, "gpt-4", "/responses")
            .unwrap();
        let body_bytes = request.body().unwrap().as_bytes().unwrap();
        let body_val: serde_json::Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_val["stream"], true);
        assert!(body_val.get("stream_options").is_none());
    }

    #[test]
    fn provider_core_finalize_request_non_stream_forces_stream_false() {
        // Not merely absent: with `proxy.stream` off the client's own
        // `"stream": true` has to be overridden, so the flag is always written.
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        let core = ProviderCore::new(&provider, Client::new());
        let body = serde_json::json!({"model": "gpt-4", "messages": [], "stream": true});
        let request = core
            .finalize_request(body, false, "gpt-4", "/chat/completions")
            .unwrap();
        let body_bytes = request.body().unwrap().as_bytes().unwrap();
        let body_val: serde_json::Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_val["stream"], false);
        assert!(body_val.get("stream_options").is_none());
    }

    #[test]
    fn provider_core_finalize_request_rejects_a_non_object_body() {
        // `proxy_request` rejects these before they get here, but a new caller
        // must not get a silent pass-through: an array would reach the upstream
        // with a `model` that was never remapped.
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        let core = ProviderCore::new(&provider, Client::new());
        for body in [
            serde_json::json!(["not", "an", "object"]),
            serde_json::json!("scalar"),
        ] {
            let err = core
                .finalize_request(body, false, "gpt-4", "/chat/completions")
                .unwrap_err();
            assert!(err.contains("JSON object"), "unexpected error: {err}");
        }
    }

    #[test]
    fn provider_core_apply_auth_header_with_api_key() {
        let mut provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        provider.api_key = Some("sk-secret".to_string());
        let core = ProviderCore::new(&provider, Client::new());
        let builder = core.client().post("http://127.0.0.1:8080/test");
        let request = core.apply_auth_header(builder).build().unwrap();
        assert_eq!(
            request.headers().get("authorization").unwrap(),
            "Bearer sk-secret"
        );
    }

    #[test]
    fn provider_core_apply_auth_header_without_api_key() {
        let provider =
            create_test_provider("p1", ProviderType::OpenAICompat, "http://127.0.0.1:8080");
        let core = ProviderCore::new(&provider, Client::new());
        let builder = core.client().post("http://127.0.0.1:8080/test");
        let request = core.apply_auth_header(builder).build().unwrap();
        assert!(request.headers().get("authorization").is_none());
    }

    // ── create_provider ──

    #[test]
    fn create_provider_returns_correct_type_for_each_variant() {
        let client = Client::new();
        for provider_type in [
            ProviderType::OpenAICompat,
            ProviderType::DeepSeek,
            ProviderType::Zhipu,
            ProviderType::Ollama,
            ProviderType::Llamacpp,
        ] {
            let provider = create_test_provider("p1", provider_type, "http://127.0.0.1:8080");
            let _upstream = create_provider(&provider, client.clone());
        }
    }
}
