use super::*;

/// Sanitize ordinary JSON ingress and egress. Vault/auth traffic has its own
/// sensitive DTOs and must never pass through content redaction. Large streaming
/// exports are sanitized record-by-record by their producer instead.
pub async fn http_middleware(
    axum::extract::State(state): axum::extract::State<Arc<crate::AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::{
        body::{to_bytes, Body},
        http::header,
        response::IntoResponse,
    };
    let path = request.uri().path();
    if !path.starts_with("/api/")
        || path.starts_with("/api/secrets")
        || path.starts_with("/api/auth/")
        || path == "/api/health"
    {
        return next.run(request).await;
    }
    let actor = request
        .extensions()
        .get::<tower_cookies::Cookies>()
        .and_then(|cookies| {
            crate::auth::extract_user_id(&state, Some(request.headers()), cookies).ok()
        });
    let scoped = |rules: Arc<Redactor>| {
        Arc::new(match actor {
            Some(user) => rules.scoped_for(user),
            None => rules.organization_only(),
        })
    };
    let global = match state.conn().and_then(|mut conn| snapshot(&mut conn)) {
        Ok(rules) => rules,
        Err(error) => return error.into_response(),
    };
    // A scoped empty view still shares its catalog. Reserve before buffering
    // or waiting on handlers so slow callers cannot pin unlimited generations.
    let mut permit = if global.is_empty() {
        None
    } else {
        match HTTP_REDACTION_GATE.try_acquire() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return AppError::ServiceUnavailable("Content redaction is busy; retry shortly")
                    .into_response()
            }
        }
    };
    let rules = scoped(global);
    let request = if !rules.is_empty() && is_json(request.headers()) {
        let (mut parts, body) = request.into_parts();
        let bytes = match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            to_bytes(body, 16 * 1024 * 1024),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Err(_) => {
                return AppError::GatewayTimeout("Content request body timed out").into_response()
            }
            Ok(Err(_)) => {
                return AppError::PayloadTooLarge("JSON exceeds secret-redaction budget".into())
                    .into_response()
            }
        };
        if let Err(error) = validate_json_budget(&bytes) {
            return error.into_response();
        }
        let mut value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return AppError::BadRequest("Invalid JSON").into_response(),
        };
        rules.redact_transport_json(&mut value);
        let body = match serde_json::to_vec(&value) {
            Ok(body) => body,
            Err(_) => return unavailable().into_response(),
        };
        parts.headers.remove(header::CONTENT_LENGTH);
        axum::extract::Request::from_parts(parts, Body::from(body))
    } else {
        request
    };
    let response = next.run(request).await;
    let latest = match state
        .conn()
        .and_then(|mut conn| snapshot(&mut conn))
        .map(scoped)
    {
        Ok(rules) => rules,
        Err(error) => return error.into_response(),
    };
    if latest.is_empty() || !is_json(response.headers()) {
        return response;
    }
    if permit.is_none() {
        permit = match HTTP_REDACTION_GATE.try_acquire() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return AppError::ServiceUnavailable("Content redaction is busy; retry shortly")
                    .into_response()
            }
        };
    }
    let _permit = permit;
    let (mut parts, body) = response.into_parts();
    let bytes = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        to_bytes(body, 16 * 1024 * 1024),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Err(_) => {
            return AppError::GatewayTimeout("Content response body timed out").into_response()
        }
        Ok(Err(_)) => {
            return AppError::ServiceUnavailable(
                "Use paginated history: response exceeds redaction budget",
            )
            .into_response()
        }
    };
    if let Err(error) = validate_json_budget(&bytes) {
        return error.into_response();
    }
    let mut value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return unavailable().into_response(),
    };
    latest.redact_transport_json(&mut value);
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    match serde_json::to_vec(&value) {
        Ok(bytes) => axum::response::Response::from_parts(parts, Body::from(bytes)),
        Err(_) => unavailable().into_response(),
    }
}
fn is_json(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime == "application/json" || mime.ends_with("+json"))
        })
}
