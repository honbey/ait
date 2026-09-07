pub mod analytics;
pub mod apikeys;
pub mod logs;
pub mod models;
pub mod providers;
pub mod proxy;
pub mod stats;

use axum::{Json, http::StatusCode};
use chrono::Utc;

use crate::app::{AppState, acquire_gate};
use crate::db::{AuditEvent, Database, DbError, RequestId};
use crate::error::{AitError, internal_error};

/// Record an admin action in the audit log.
///
/// Every provider / model / api-key handler writes the same event, so the
/// shape lives here rather than being spelled out nine times.
pub(crate) fn audit(
    state: &AppState,
    request_id: RequestId,
    action: &str,
    resource: &str,
    resource_id: String,
) {
    state.log_manager.log_audit(AuditEvent {
        timestamp: Utc::now(),
        request_id: request_id.0,
        action: action.to_string(),
        resource: resource.to_string(),
        resource_id,
        detail: None,
    });
}

/// Drop everything derived from a provider row that changed or went away.
///
/// `model_cache` entries carry the provider they resolved to, and a provider
/// edit can flip `enabled` for all of them, so the per-model verdicts go too.
pub(crate) fn invalidate_provider(state: &AppState, id: &str) {
    state.provider_cache.remove(id);
    state.model_cache.retain(|_, v| v.0.1.id != id);
    state.negative_model_cache.clear();
    state.invalidate_model_list();
}

/// Run a blocking DB call, mapping both failure layers to a response.
///
/// The two error steps are easy to mix up where they are spelled out: the
/// outer one is the blocking pool failing (always a 500), the inner one is
/// the query's own [`DbError`], which carries a real status (404/409).
pub(crate) async fn db_call<T, F>(state: &AppState, f: F) -> Result<T, (StatusCode, Json<AitError>)>
where
    T: Send + 'static,
    F: FnOnce(&Database) -> Result<T, DbError> + Send + 'static,
{
    let db = state.db.clone();
    // Same gate as the proxy path's lookups: one of these occupies a blocking
    // thread while it waits on SQLite, so an unthrottled burst of console
    // polling would queue in front of the proxy's own auth and model lookups.
    let permit = acquire_gate(&state.admin_db_permits).await?;
    let result = crate::run_blocking(move || f(&db)).await;
    drop(permit);
    result
        .map_err(internal_error)?
        .map_err(|e| AitError::from_db_error(e).into_response())
}

pub(crate) fn validate_string(
    value: &str,
    field_name: &str,
    max: usize,
    allowed_chars: fn(char) -> bool,
) -> Result<String, AitError> {
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        return Err(AitError::bad_request(format!(
            "{} must not be empty",
            field_name
        )));
    }
    if trimmed.len() > max {
        return Err(AitError::bad_request(format!(
            "{} must not exceed {} characters",
            field_name, max
        )));
    }
    if !trimmed.chars().all(allowed_chars) {
        return Err(AitError::bad_request(format!(
            "{} contains invalid characters",
            field_name
        )));
    }
    Ok(trimmed)
}

pub(crate) fn ident_chars(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.')
}

pub(crate) fn model_name_chars(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | ':')
}

pub(crate) fn upstream_model_chars(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | ':' | '/' | '(' | ')' | '@')
}

pub(crate) fn uuid_chars(c: char) -> bool {
    c.is_ascii_hexdigit() || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(c: char) -> bool {
        ident_chars(c)
    }

    #[test]
    fn empty_and_whitespace_rejected() {
        assert!(validate_string("", "name", 128, ident).is_err());
        assert!(validate_string("   ", "name", 128, ident).is_err());
    }

    #[test]
    fn too_long_rejected() {
        let long = "a".repeat(129);
        assert!(validate_string(&long, "name", 128, ident).is_err());
    }

    #[test]
    fn invalid_characters_rejected() {
        assert!(validate_string("bad#name", "name", 128, ident).is_err());
        assert!(validate_string("bad/name", "name", 128, ident).is_err());
    }

    #[test]
    fn valid_value_trimmed_and_accepted() {
        assert_eq!(
            validate_string("  my-name_1  ", "name", 128, ident).unwrap(),
            "my-name_1"
        );
        assert_eq!(
            validate_string("model-1:latest", "name", 128, model_name_chars).unwrap(),
            "model-1:latest"
        );
        assert_eq!(
            validate_string("abc-123", "id", 40, uuid_chars).unwrap(),
            "abc-123"
        );
        assert!(validate_string("abc@!$", "id", 40, uuid_chars).is_err());
    }
}
