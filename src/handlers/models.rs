use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::serde::ts_seconds;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::db::{Model, ModelUpdate, RequestId};
use crate::error::{AitError, not_found};
use crate::handlers::{
    audit, db_call, model_name_chars, upstream_model_chars, uuid_chars, validate_string,
};

// ── Model types ──

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelResponse {
    id: String,
    name: String,
    provider_id: String,
    upstream_model: String,
    enabled: bool,
    #[serde(with = "ts_seconds")]
    created_at: DateTime<Utc>,
    #[serde(with = "ts_seconds")]
    updated_at: DateTime<Utc>,
}

impl From<Model> for ModelResponse {
    fn from(m: Model) -> Self {
        Self {
            id: m.id,
            name: m.name,
            provider_id: m.provider_id,
            upstream_model: m.upstream_model,
            enabled: m.enabled,
            created_at: m.created_at,
            updated_at: m.updated_at,
        }
    }
}

#[derive(Deserialize)]
pub struct CreateModelRequest {
    pub name: String,
    pub provider_id: String,
    pub upstream_model: String,
    pub enabled: bool,
}

#[derive(Deserialize)]
pub struct UpdateModelRequest {
    pub provider_id: Option<String>,
    pub upstream_model: Option<String>,
    pub enabled: Option<bool>,
}

impl From<CreateModelRequest> for Model {
    fn from(r: CreateModelRequest) -> Self {
        Model {
            id: String::new(),
            name: r.name,
            provider_id: r.provider_id,
            upstream_model: r.upstream_model,
            enabled: r.enabled,
            created_at: chrono::DateTime::default(),
            updated_at: chrono::DateTime::default(),
        }
    }
}

// ── Model handlers ──

pub async fn create_model(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Json(input): Json<CreateModelRequest>,
) -> Result<(StatusCode, Json<ModelResponse>), (StatusCode, Json<AitError>)> {
    let name = validate_string(&input.name, "name", 128, model_name_chars)?;
    let provider_id = validate_string(&input.provider_id, "provider_id", 40, uuid_chars)?;
    let upstream_model = validate_string(
        &input.upstream_model,
        "upstream_model",
        128,
        upstream_model_chars,
    )?;
    let model = Model {
        id: String::new(),
        name,
        provider_id,
        upstream_model,
        enabled: input.enabled,
        created_at: chrono::DateTime::default(),
        updated_at: chrono::DateTime::default(),
    };
    let inserted = db_call(&state, move |db| db.insert_model(model)).await?;

    // The name may have been cached as unknown while it did not exist yet;
    // without this the new model would keep 404ing until the entry expired.
    state.negative_model_cache.remove(&inserted.name);
    state.invalidate_model_list();
    audit(&state, request_id, "create", "model", inserted.name.clone());

    Ok((StatusCode::CREATED, Json(ModelResponse::from(inserted))))
}

pub async fn list_models(
    State(state): State<AppState>,
) -> Result<Json<Vec<ModelResponse>>, (StatusCode, Json<AitError>)> {
    let models = db_call(&state, move |db| db.list_models()).await?;
    Ok(Json(models.into_iter().map(ModelResponse::from).collect()))
}

pub async fn get_model(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<ModelResponse>, (StatusCode, Json<AitError>)> {
    // Same check `create_model` and `update_model` run on a name: the path is
    // attacker-controlled too, and a name that could not have been stored has
    // no business reaching the query.
    let name = validate_string(&name, "name", 128, model_name_chars)?;
    let name_clone = name.clone();
    let model = db_call(&state, move |db| db.get_model(&name_clone))
        .await?
        .ok_or_else(|| not_found(format!("Model '{}' not found", name)))?;

    Ok(Json(ModelResponse::from(model)))
}

pub async fn delete_model(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(name): Path<String>,
) -> Result<(StatusCode,), (StatusCode, Json<AitError>)> {
    let name = validate_string(&name, "name", 128, model_name_chars)?;
    let name_clone = name.clone();
    if !db_call(&state, move |db| db.delete_model(&name_clone)).await? {
        return Err(not_found(format!("Model '{}' not found", name)));
    }

    state.model_cache.remove(&name);
    state.invalidate_model_list();
    audit(&state, request_id, "delete", "model", name);

    Ok((StatusCode::NO_CONTENT,))
}

pub async fn update_model(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(name): Path<String>,
    Json(input): Json<UpdateModelRequest>,
) -> Result<Json<ModelResponse>, (StatusCode, Json<AitError>)> {
    let model_name = validate_string(&name, "name", 128, model_name_chars)?;
    let provider_id = input
        .provider_id
        .map(|v| validate_string(&v, "provider_id", 40, uuid_chars))
        .transpose()?;
    let upstream_model = input
        .upstream_model
        .map(|v| validate_string(&v, "upstream_model", 128, upstream_model_chars))
        .transpose()?;
    let updates = ModelUpdate {
        name: model_name.clone(),
        provider_id,
        upstream_model,
        enabled: input.enabled,
    };
    let model = db_call(&state, move |db| db.update_model(&updates)).await?;

    state.model_cache.remove(&model_name);
    // Re-enabling a disabled model has to clear the "unknown" verdict too,
    // otherwise the model stays invisible for the rest of the negative TTL.
    state.negative_model_cache.remove(&model_name);
    state.invalidate_model_list();
    audit(&state, request_id, "update", "model", model_name);

    Ok(Json(ModelResponse::from(model)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{create_test_state, send_request, test_router};
    use axum::Router;
    use axum::http::Method;
    use tempfile::TempDir;

    async fn setup() -> (Router, TempDir) {
        let (state, dir) = create_test_state();
        (test_router(state), dir)
    }

    /// Create a provider and return its id, so models have a valid provider.
    async fn create_provider(router: &Router) -> String {
        let resp = send_request(
            router,
            Method::POST,
            "/api/providers",
            None,
            Some(serde_json::json!({
                "name": "test-provider",
                "type": "openai_compat",
                "base_url": "http://127.0.0.1:8080",
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(resp.status, StatusCode::CREATED);
        resp.json["id"].as_str().unwrap().to_string()
    }

    async fn create_model(router: &Router, provider_id: &str, name: &str) -> serde_json::Value {
        let resp = send_request(
            router,
            Method::POST,
            "/api/models",
            None,
            Some(serde_json::json!({
                "name": name,
                "provider_id": provider_id,
                "upstream_model": name,
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(
            resp.status,
            StatusCode::CREATED,
            "create model should succeed"
        );
        resp.json
    }

    #[tokio::test]
    async fn create_model_returns_created() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        let json = create_model(&router, &provider_id, "gpt-test").await;
        assert_eq!(json["name"], "gpt-test");
        assert_eq!(json["provider_id"], provider_id);
        assert_eq!(json["upstream_model"], "gpt-test");
        assert_eq!(json["enabled"], serde_json::Value::Bool(true));
    }

    #[tokio::test]
    async fn create_model_invalid_name_bad_request() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        let resp = send_request(
            &router,
            Method::POST,
            "/api/models",
            None,
            Some(serde_json::json!({
                "name": "bad#name",
                "provider_id": provider_id,
                "upstream_model": "bad#name",
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.json["code"], 400);
    }

    #[tokio::test]
    async fn create_model_unknown_provider_not_found() {
        let (router, _dir) = setup().await;
        let resp = send_request(
            &router,
            Method::POST,
            "/api/models",
            None,
            Some(serde_json::json!({
                "name": "gpt-test",
                "provider_id": "00000000-0000-0000-0000-000000000000",
                "upstream_model": "gpt-test",
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_and_get_model() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        create_model(&router, &provider_id, "gpt-test").await;

        let resp = send_request(&router, Method::GET, "/api/models", None, None).await;
        assert_eq!(resp.status, StatusCode::OK);
        let models = resp.json.as_array().expect("list should return an array");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["name"], "gpt-test");

        let resp = send_request(&router, Method::GET, "/api/models/gpt-test", None, None).await;
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.json["upstream_model"], "gpt-test");
    }

    #[tokio::test]
    async fn update_model_changes_upstream() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        create_model(&router, &provider_id, "gpt-test").await;
        let resp = send_request(
            &router,
            Method::PUT,
            "/api/models/gpt-test",
            None,
            Some(serde_json::json!({
                "upstream_model": "gpt-upstream-v2",
                "enabled": false,
            })),
        )
        .await;
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.json["upstream_model"], "gpt-upstream-v2");
        assert_eq!(resp.json["enabled"], serde_json::Value::Bool(false));
    }

    /// A name the API would never have stored, sent as a path segment. `$` is
    /// a legal URI character, so it reaches the handler undecoded.
    const INVALID_MODEL_NAME: &str = "bad$name";

    #[tokio::test]
    async fn get_model_invalid_name_bad_request() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        create_model(&router, &provider_id, "gpt-test").await;
        let resp = send_request(
            &router,
            Method::GET,
            &format!("/api/models/{INVALID_MODEL_NAME}"),
            None,
            None,
        )
        .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.json["code"], 400);
    }

    #[tokio::test]
    async fn delete_model_invalid_name_bad_request() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        create_model(&router, &provider_id, "gpt-test").await;
        let resp = send_request(
            &router,
            Method::DELETE,
            &format!("/api/models/{INVALID_MODEL_NAME}"),
            None,
            None,
        )
        .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.json["code"], 400);
        // Rejected before any DB call, so the model it did not match survives.
        let resp = send_request(&router, Method::GET, "/api/models/gpt-test", None, None).await;
        assert_eq!(resp.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn delete_model_removes_and_get_returns_404() {
        let (router, _dir) = setup().await;
        let provider_id = create_provider(&router).await;
        create_model(&router, &provider_id, "gpt-test").await;
        let resp = send_request(&router, Method::DELETE, "/api/models/gpt-test", None, None).await;
        assert_eq!(resp.status, StatusCode::NO_CONTENT);
        let resp = send_request(&router, Method::GET, "/api/models/gpt-test", None, None).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
    }
}
