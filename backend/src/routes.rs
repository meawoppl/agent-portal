use axum::{
    extract::Request,
    http::{header, HeaderValue},
    middleware::Next,
    response::Response,
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use governor::clock::QuantaInstant;
use governor::middleware::NoOpMiddleware;
use shared::{
    api::{HealthResponse, FEDERATION_DISCOVERY_PATH},
    WsEndpoint,
};
use std::sync::Arc;
use tower_cookies::CookieManagerLayer;
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::key_extractor::SmartIpKeyExtractor;
use tower_governor::GovernorLayer;
use tower_http::cors::{Any, CorsLayer};

use crate::handlers;
use crate::AppState;

/// Compress ordinary JSON reads once the response has passed redaction.
async fn compress_json_reads(request: Request, next: Next) -> Response {
    use axum::http::{Extensions, HeaderMap, Method, StatusCode, Version};
    use tower::{Layer, ServiceExt};
    use tower_http::compression::predicate::{Predicate, SizeAbove};

    let path = request.uri().path();
    if request.method() != Method::GET
        || !path.starts_with("/api/")
        || ["/api/secrets", "/api/auth/", "/api/agent/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
    {
        return next.run(request).await;
    }
    let json = |_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions| {
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                matches!(
                    value.split(';').next(),
                    Some("application/json" | "application/problem+json")
                )
            })
    };
    let service = tower_http::compression::CompressionLayer::new()
        .compress_when(SizeAbove::new(1024).and(json))
        .layer(next);
    match service.oneshot(request).await {
        Ok(response) => response.map(axum::body::Body::new),
        Err(never) => match never {},
    }
}

pub const ROOT: &str = "/";
pub const DASHBOARD: &str = "/dashboard";
pub const BANNED: &str = "/banned";
pub const ACCESS_DENIED: &str = "/access-denied";

pub const AUTH_GOOGLE: &str = "/api/auth/google";
pub const AUTH_GOOGLE_CALLBACK: &str = "/api/auth/google/callback";
pub const AUTH_GITHUB: &str = "/api/auth/github";
pub const AUTH_GITHUB_CALLBACK: &str = "/api/auth/github/callback";
pub const AUTH_ME: &str = "/api/auth/me";
pub const AUTH_REFRESH: &str = "/api/auth/refresh";
pub const AUTH_TOKEN_LOGIN: &str = "/api/auth/token-login";
pub const AUTH_LOGOUT: &str = "/api/auth/logout";
pub const AUTH_DEV_LOGIN: &str = "/api/auth/dev-login";
pub const AUTH_DEVICE_LOGIN: &str = "/api/auth/device-login";

/// Whether a script/style/wasm path carries Trunk's content hash in its
/// filename (`base-545c8725d321f26d.css`, `frontend-664e49a7ece9c11e_bg.wasm`).
/// Trunk trims leading zeros, so the hash can be shorter than 16 hex digits.
/// Snippet files only hash the directory by crate, not each file's contents, so
/// they are not hashed.
pub(crate) fn is_content_hashed_asset(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let Some(stem) = [".js", ".css", ".wasm"]
        .iter()
        .find_map(|ext| file.strip_suffix(ext))
    else {
        return false;
    };
    let stem = stem.strip_suffix("_bg").unwrap_or(stem);
    stem.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty()
            && (12..=16).contains(&hash.len())
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Script, style and wasm assets whose URL does not change with their bytes
/// (the service worker, `katex-helper.js`, wasm-bindgen snippets) must
/// revalidate. Marking them immutable strands browsers on stale copies, which
/// then fail the `integrity` check in a fresh `index.html` and block startup.
async fn unhashed_assets_no_cache(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let unhashed = [".js", ".css", ".wasm"]
        .iter()
        .any(|ext| path.ends_with(ext))
        && !is_content_hashed_asset(path);
    let mut response = next.run(request).await;
    if unhashed {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    response
}

pub const AUTH_DEVICE: &str = "/api/auth/device";
pub const AUTH_DEVICE_CODE: &str = "/api/auth/device/code";
pub const AUTH_DEVICE_POLL: &str = "/api/auth/device/poll";
pub const AUTH_DEVICE_APPROVE: &str = "/api/auth/device/approve";
pub const AUTH_DEVICE_DENY: &str = "/api/auth/device/deny";

/// Per-IP rate limiting layer (via SmartIpKeyExtractor for proxy support)
///
/// `finish` only fails on zero burst/period; the error propagates so a
/// misconfigured limiter fails startup loudly instead of panicking.
fn rate_limit(
    per_second: u64,
    burst_size: u32,
) -> anyhow::Result<
    GovernorLayer<SmartIpKeyExtractor, NoOpMiddleware<QuantaInstant>, axum::body::Body>,
> {
    let config = GovernorConfigBuilder::default()
        .per_second(per_second)
        .burst_size(burst_size)
        .key_extractor(SmartIpKeyExtractor)
        .finish()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid rate-limit config: per_second={per_second}, burst_size={burst_size}"
            )
        })?;
    Ok(GovernorLayer::new(Arc::new(config)))
}

fn rate_limited_routes(app_state: Arc<AppState>) -> anyhow::Result<Router> {
    // Rate-limited device-code creation. Keep this strict: creating a code is
    // user-visible work and should not be spammed.
    let auth_device_code_routes = Router::new()
        .route(AUTH_DEVICE_CODE, post(handlers::device_flow::device_code))
        .route(
            "/api/auth/linked/code",
            post(handlers::federation::enrollment::start),
        )
        .layer(rate_limit(6, 10)?)
        .with_state(app_state.clone());

    // Rate-limited device polling. The CLI polls every 5s, and this limiter is
    // per-IP, so it must sustain normal polling plus a few machines behind one
    // NAT without draining the burst during a slow browser approval (#1047).
    let auth_device_poll_routes = Router::new()
        .route(AUTH_DEVICE_POLL, post(handlers::device_flow::device_poll))
        .route(
            "/api/auth/linked/poll",
            post(handlers::federation::enrollment::poll),
        )
        .layer(rate_limit(2, 30)?)
        .with_state(app_state.clone());

    // Rate-limited browser auth routes. These endpoints either initiate OAuth
    // or consume OAuth callback codes, so keep them separate from ordinary
    // authenticated API traffic.
    let auth_login_routes = Router::new()
        .route(AUTH_GOOGLE, get(handlers::auth::login))
        .route(AUTH_GOOGLE_CALLBACK, get(handlers::auth::callback))
        .route(AUTH_GITHUB, get(handlers::auth::github_login))
        .route(AUTH_GITHUB_CALLBACK, get(handlers::auth::github_callback))
        .route(AUTH_DEV_LOGIN, get(handlers::auth::dev_login))
        .route(AUTH_DEVICE_LOGIN, get(handlers::auth::device_login))
        .layer(rate_limit(2, 20)?)
        .with_state(app_state.clone());

    // Rate-limited device approval actions. The verify page remains unthrottled
    // enough for normal browser refreshes, while mutating approve/deny submits
    // get explicit abuse protection.
    let auth_device_action_routes = Router::new()
        .route(
            AUTH_DEVICE_APPROVE,
            post(handlers::device_flow::device_approve),
        )
        .route(AUTH_DEVICE_DENY, post(handlers::device_flow::device_deny))
        .route(
            "/api/auth/linked",
            get(handlers::federation::enrollment::approval)
                .post(handlers::federation::enrollment::decide),
        )
        .layer(rate_limit(2, 20)?)
        .with_state(app_state.clone());

    // Rate-limited download routes
    let download_routes = Router::new()
        .route(
            "/api/download/install.sh",
            get(handlers::downloads::install_script),
        )
        .route(
            "/api/download/proxy",
            get(handlers::downloads::proxy_binary).head(handlers::downloads::proxy_binary),
        )
        .layer(rate_limit(6, 10)?)
        .with_state(app_state);

    Ok(Router::new()
        .merge(auth_device_code_routes)
        .merge(auth_device_poll_routes)
        .merge(auth_login_routes)
        .merge(auth_device_action_routes)
        .merge(download_routes))
}

fn public_and_infra_routes() -> anyhow::Result<Router<Arc<AppState>>> {
    Ok(Router::new()
        // Legacy exhibit links stay valid without embedding its marketing media.
        .merge(handlers::aperture::router())
        .merge(handlers::shared_hosts::routes())
        .route(
            "/api/pebble",
            get(handlers::pebble::get).put(handlers::pebble::update),
        )
        .route("/api/pebble/rotate", post(handlers::pebble::rotate))
        .route(
            "/api/webhooks/pebble/{id}",
            post(handlers::pebble::receive).layer(rate_limit(1, 30)?),
        )
        // Health check endpoint
        .route(
            "/api/health",
            get(|| async {
                Json(HealthResponse {
                    status: "OK".to_string(),
                    version: crate::BUILD_INFO.version.to_string(),
                })
            }),
        )
        .route(
            FEDERATION_DISCOVERY_PATH,
            get(handlers::federation_discovery::discovery),
        )
        // Native mobile app-link association files. These must be served at
        // exact well-known paths, before the SPA fallback below.
        .route(
            "/.well-known/assetlinks.json",
            get(handlers::mobile_links::assetlinks),
        )
        .route(
            "/.well-known/apple-app-site-association",
            get(handlers::mobile_links::apple_app_site_association),
        )
        // Privacy policy (public, server-rendered from live config; must be an
        // exact route so it beats the SPA fallback below).
        .route("/privacy", get(handlers::privacy::privacy_policy))
        // App configuration (public, no auth required)
        .route("/api/config", get(handlers::config::get_config))
        .route(
            "/api/plugins",
            get(handlers::plugins::list_plugins).patch(handlers::plugins::set_session_plugin),
        )
        .route(
            "/api/shared-hosts/{host}/reconcile",
            post(handlers::shared_dispatch::reconcile),
        )
        .route(
            "/api/shared-hosts/{host}/workers/{session}/claim",
            post(handlers::shared_dispatch::claim),
        )
        .route(
            "/api/shared-hosts/{host}/workers/{session}/status",
            post(handlers::shared_dispatch::status),
        ))
}

fn session_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/sessions", get(handlers::sessions::list_sessions))
        .route(
            "/api/sessions/{id}",
            get(handlers::sessions::get_session).delete(handlers::sessions::delete_session),
        )
        .route(
            "/api/sessions/{id}/name",
            patch(handlers::sessions::rename_session),
        )
        .route(
            "/api/sessions/{id}/model",
            patch(handlers::sessions::set_session_model),
        )
        .route(
            "/api/sessions/{id}/stop",
            post(handlers::sessions::stop_session),
        )
        .route(
            "/api/sessions/{id}/pause",
            post(handlers::sessions::pause_session),
        )
        .route(
            "/api/sessions/{id}/resume",
            post(handlers::sessions::resume_session),
        )
        .route(
            "/api/sessions/{session_id}/fork",
            post(handlers::launchers::fork_session),
        )
        // Session member management routes
        .route(
            "/api/sessions/{id}/members",
            get(handlers::sessions::list_session_members)
                .post(handlers::sessions::add_session_member),
        )
        .route(
            "/api/sessions/{id}/members/{user_id}",
            delete(handlers::sessions::remove_session_member)
                .patch(handlers::sessions::update_session_member_role),
        )
        .route(
            "/api/sessions/{id}/messages",
            get(handlers::messages::list_messages).post(handlers::messages::create_message),
        )
        .route(
            "/api/sessions/{id}/edit-stack",
            get(handlers::edit_stack::list_edit_stack)
                .post(handlers::edit_stack::create_edit_stack_items),
        )
        .route(
            "/api/sessions/{id}/edit-stack/{item_id}",
            patch(handlers::edit_stack::update_edit_stack_item)
                .delete(handlers::edit_stack::delete_edit_stack_item),
        )
        .route(
            "/api/sessions/{id}/edit-stack/{item_id}/image",
            get(handlers::edit_stack::get_edit_stack_item_image),
        )
        .route(
            "/api/sessions/{id}/turn-metrics",
            get(handlers::turn_metrics::list_turn_metrics),
        )
        // Port forwarding (docs/PORT_FORWARDING.md): one forward per session,
        // so the mutation/open routes carry no port. Same handlers mounted for
        // browser (cookie) and CLI (Bearer token) path conventions.
        .route(
            "/api/sessions/{id}/forwards",
            get(handlers::forwards::list_forwards)
                .post(handlers::forwards::create_forward)
                .delete(handlers::forwards::delete_forward),
        )
        .route(
            "/api/sessions/{id}/forwards/open",
            get(handlers::forward_proxy::open_forward),
        )
        .route(
            "/api/sessions/{id}/forwards/public",
            patch(handlers::forwards::set_forward_public),
        )
        // The caller's forwards across sessions, for Settings ▸ Sessions.
        .route("/api/forwards", get(handlers::forwards::list_user_forwards))
        // Image serving endpoint — authenticated (closes #786). Auth check
        // lives in the handler via `extract_user_id`, matching the pattern
        // every other cookie-gated handler in this router uses.
        .route("/api/images/{id}", get(handlers::images::serve_image))
        .route(
            "/api/sessions/{id}/files/pull",
            get(handlers::files::pull_session_file),
        )
        // Working groups (sessions arranged side by side as lanes)
        .route(
            "/api/groups",
            get(handlers::working_groups::list_groups).post(handlers::working_groups::create_group),
        )
        .route(
            "/api/groups/{id}",
            patch(handlers::working_groups::update_group)
                .delete(handlers::working_groups::delete_group),
        )
        .route(
            "/api/sessions/{parent}/spawn-policy",
            get(handlers::session_spawn::get_policy).patch(handlers::session_spawn::set_policy),
        )
        .route(
            "/api/sessions/{parent}/spawn-requests",
            get(handlers::session_spawn::list_requests),
        )
        .route(
            "/api/sessions/{parent}/spawn-requests/{request}/approve",
            post(handlers::session_spawn::approve),
        )
        .route(
            "/api/sessions/{parent}/spawn-requests/{request}/deny",
            post(handlers::session_spawn::deny),
        )
}

fn agent_routes(max_video_bytes: usize, max_audio_bytes: usize) -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/agent/sessions/{id}/forwards",
            get(handlers::forwards::list_forwards)
                .post(handlers::forwards::create_forward)
                .delete(handlers::forwards::delete_forward),
        )
        // Inter-agent messaging: list your sessions, post a message into one
        // (cookie or Bearer-token auth; same-user only).
        .route(
            "/api/agent/sessions",
            get(handlers::agent_comms::list_agent_sessions),
        )
        .route(
            "/api/agent/sessions/{id}/attachments",
            post(handlers::agent_attachments::upload),
        )
        .route(
            "/api/agent/sessions/{id}/message",
            post(handlers::agent_comms::send_agent_message),
        )
        .route(
            "/api/agent/sessions/{id}/edit-stack",
            get(handlers::edit_stack::list_agent_edit_stack)
                .post(handlers::edit_stack::create_agent_edit_stack_items),
        )
        // `agent-portal message peek`: summarized recent activity, read-only.
        .route(
            "/api/agent/sessions/{id}/messages",
            get(handlers::agent_comms::peek_agent_messages),
        )
        .route(
            "/api/agent/sessions/{id}/history",
            get(handlers::agent_comms::download_agent_history),
        )
        .route(
            "/api/agent/sessions/{id}/follow",
            get(handlers::agent_follow::follow),
        )
        // `agent-portal show <file>`: display media in a session transcript.
        // Raise the request-body limit to the configured video cap; the
        // handler enforces the exact per-kind cap. Without this override
        // axum's 2 MB default would reject most media uploads.
        .route(
            "/api/agent/sessions/{id}/media",
            post(handlers::agent_comms::show_media)
                .layer(axum::extract::DefaultBodyLimit::max(max_video_bytes)),
        )
        // `agent-portal show <file>.md`: display a Markdown document. The
        // handler caps the text at `MAX_SHOW_DOCUMENT_BYTES`, well inside
        // axum's default body limit.
        .route(
            "/api/agent/sessions/{id}/document",
            post(handlers::agent_comms::show_document),
        )
        .route(
            "/api/agent/sessions/{id}/scheduled-report",
            post(handlers::agent_comms::post_scheduled_report),
        )
        // `agent-portal progress`: create/update/clear a live progress bar.
        .route(
            "/api/agent/sessions/{id}/progress",
            post(handlers::agent_comms::post_agent_progress),
        )
        .route(
            "/api/agent/sessions/{id}/group-blockers",
            get(handlers::agent_comms::group_blockers),
        )
        // `agent-portal group status`: the lane's one-line status.
        .route(
            "/api/agent/sessions/{id}/group-status",
            post(handlers::agent_comms::post_group_status),
        )
        .route(
            "/api/agent/sessions/{parent}/children",
            get(handlers::session_spawn::children).post(handlers::session_spawn::start),
        )
        .route(
            "/api/agent/sessions/{parent}/children/{child}/stop",
            post(handlers::session_spawn::stop_child),
        )
        // Serve videos shown via `agent-portal show`, with HTTP Range support.
        .route("/api/media/{id}", get(handlers::media_store::serve_media))
        // Voice recordings post the whole utterance as the body; the handler
        // enforces the exact cap, but axum's 2 MB default would reject a long
        // one first.
        .route(
            "/api/stt/transcribe",
            post(handlers::stt::transcribe)
                .layer(axum::extract::DefaultBodyLimit::max(max_audio_bytes)),
        )
}

fn history_and_metrics_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/history/sessions/{user}/{session}/recovery",
            get(handlers::history_restore::restore_status)
                .post(handlers::history_restore::restore_history),
        )
        // Session-history browser over the long-term archive. Visibility
        // (owner / shared / admin) is enforced in each handler.
        .route(
            "/api/history/sessions",
            get(handlers::history::list_history_sessions),
        )
        .route(
            "/api/history/sessions/{user}/{session}/manifest",
            get(handlers::history::get_history_manifest),
        )
        .route(
            "/api/history/sessions/{user}/{session}/messages",
            get(handlers::history::get_history_messages),
        )
        .route(
            "/api/history/sessions/{user}/{session}/restore",
            post(handlers::session_restore::restore_session),
        )
        .route(
            "/api/history/media/{user}/{session}/{media_id}",
            get(handlers::history::get_history_media),
        )
        .route(
            "/api/metrics/recent",
            get(handlers::turn_metrics::list_recent_user_turn_metrics),
        )
        .route(
            "/api/metrics/turns",
            get(handlers::turn_metrics::list_aggregated_turn_metrics),
        )
}

fn auth_and_account_routes() -> Router<Arc<AppState>> {
    Router::new()
        // Linked credentials remain confined to their approved grant.
        .route("/api/ws-ticket", post(handlers::federation::tickets::issue))
        .route(
            "/api/linked-grants",
            get(handlers::federation::credentials::list),
        )
        .route(
            "/api/linked-grants/refresh",
            post(handlers::federation::credentials::refresh),
        )
        .route(
            "/api/linked-grants/{id}",
            delete(handlers::federation::credentials::revoke),
        )
        // Proxy token management endpoints
        .route(
            "/api/proxy/resolve-session",
            post(handlers::sessions::resolve_proxy_session),
        )
        .route(
            "/api/proxy-tokens",
            get(handlers::proxy_tokens::list_tokens_handler)
                .post(handlers::proxy_tokens::create_token_handler),
        )
        .route(
            "/api/proxy-tokens/{id}",
            delete(handlers::proxy_tokens::revoke_token_handler),
        )
        .route(
            "/api/proxy-tokens/{id}/renew",
            post(handlers::proxy_tokens::renew_token_handler),
        )
        // Push notification subscriptions (mobile-apps plan C1)
        .route("/api/session-attention", get(handlers::attention::list))
        .route(
            "/api/sessions/{id}/attention",
            post(handlers::attention::update),
        )
        .route(
            "/api/push/subscriptions/{id}/test",
            post(handlers::push::test_subscription),
        )
        .route("/api/push/vapid-key", get(handlers::push::get_vapid_key))
        .route(
            "/api/push/subscriptions",
            get(handlers::push::list_subscriptions).post(handlers::push::register_subscription),
        )
        .route(
            "/api/push/subscriptions/{id}",
            delete(handlers::push::delete_subscription),
        )
        .route(
            "/api/push/prefs",
            get(handlers::push::get_prefs).put(handlers::push::put_prefs),
        )
        .route(
            "/api/settings/profile",
            put(handlers::profile::update_profile),
        )
        .route(
            "/api/settings/identities",
            get(handlers::identities::list_identities),
        )
        .route(
            "/api/settings/identities/{id}",
            delete(handlers::identities::unlink_identity),
        )
        .route(
            "/api/portal-connections",
            get(handlers::portal_connections::list_portal_connections)
                .post(handlers::portal_connections::upsert_portal_connection),
        )
        .route(
            "/api/portal-connections/{id}",
            patch(handlers::portal_connections::update_portal_connection)
                .delete(handlers::portal_connections::delete_portal_connection),
        )
        .route(
            "/api/secrets/verification",
            get(handlers::auth::secret_verification::status),
        )
        .route(
            "/api/secrets/verification/check",
            post(handlers::auth::secret_verification::check),
        )
        .route(
            "/api/secrets/verification/start",
            post(handlers::auth::secret_verification::start),
        )
        .route(AUTH_ME, get(handlers::auth::me))
        .route(AUTH_REFRESH, post(handlers::auth::refresh_token))
        .route(AUTH_TOKEN_LOGIN, post(handlers::auth::token_login))
        .route(AUTH_LOGOUT, get(handlers::auth::logout))
        // Non-rate-limited device flow verify page (form + browser refreshes)
        .route(AUTH_DEVICE, get(handlers::device_flow::device_verify_page))
}

fn scheduled_task_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/agent/sessions/{session}/schedule-access-requests",
            post(handlers::scheduled_tasks::access_cards::request),
        )
        .route(
            "/api/sessions/{session}/schedule-access-requests/{id}",
            get(handlers::scheduled_tasks::access_cards::inspect)
                .post(handlers::scheduled_tasks::access_cards::decide),
        )
        // Scheduled task management endpoints
        .route(
            "/api/scheduled-tasks/{task}/agent-access",
            get(handlers::scheduled_tasks::agent_access::grants)
                .put(handlers::scheduled_tasks::agent_access::set_grant),
        )
        .route(
            "/api/agent/sessions/{session}/scheduled-tasks",
            get(handlers::scheduled_tasks::agent_access::list),
        )
        .route(
            "/api/agent/sessions/{session}/scheduled-tasks/{task}",
            get(handlers::scheduled_tasks::agent_access::view)
                .patch(handlers::scheduled_tasks::agent_access::edit),
        )
        .route(
            "/api/scheduled-tasks",
            get(handlers::scheduled_tasks::list_tasks_handler)
                .post(handlers::scheduled_tasks::create_task_handler),
        )
        .route(
            "/api/scheduled-tasks/{id}",
            patch(handlers::scheduled_tasks::update_task_handler)
                .delete(handlers::scheduled_tasks::delete_task_handler),
        )
        .route(
            "/api/scheduled-tasks/upcoming",
            get(handlers::scheduled_tasks::upcoming_tasks_handler),
        )
        .route(
            "/api/scheduled-tasks/{id}/run-now",
            post(handlers::scheduled_tasks::run_task_now),
        )
        .route(
            "/api/scheduled-tasks/{id}/runs",
            get(handlers::scheduled_tasks::list_runs_handler),
        )
}

fn websocket_routes() -> Router<Arc<AppState>> {
    // WebSocket routes (paths from ws-bridge endpoint definitions)
    Router::new()
        .route(
            shared::SessionEndpoint::PATH,
            get(handlers::websocket::handle_session_websocket),
        )
        .route(
            shared::TunnelDataEndpoint::PATH,
            get(handlers::websocket::handle_tunnel_data_websocket),
        )
        .route(
            shared::ClientEndpoint::PATH,
            get(handlers::websocket::handle_web_client_websocket),
        )
        .route(
            shared::LauncherEndpoint::PATH,
            get(handlers::websocket::handle_launcher_websocket),
        )
}

fn launcher_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/launchers", get(handlers::launchers::list_launchers))
        .route(
            "/api/launchers/{launcher_id}/plugins",
            post(handlers::plugins::run_plugin_action),
        )
        .route(
            "/api/launchers/{launcher_id}/directories",
            get(handlers::launchers::list_directories),
        )
        .route("/api/launch", post(handlers::launchers::launch_session))
        .route(
            "/api/launchers/{launcher_id}/external-sessions/{agent}",
            get(handlers::session_imports::list_external_sessions)
                .post(handlers::session_imports::import_session),
        )
        .route(
            "/api/launchers/{launcher_id}/update",
            post(handlers::launchers::update_launcher),
        )
        .route(
            "/api/launchers/{launcher_id}/restart",
            post(handlers::launchers::restart_launcher),
        )
        .route(
            "/api/launchers/{launcher_id}/probe-agents",
            get(handlers::launchers::probe_agents),
        )
        .route(
            "/api/launchers/{launcher_id}/agent-login/start",
            post(handlers::launchers::start_agent_login),
        )
        .route(
            "/api/launchers/{launcher_id}/agent-login/{flow_id}/code",
            post(handlers::launchers::submit_agent_login_code),
        )
        .route(
            "/api/launchers/{launcher_id}/agent-login/{flow_id}",
            get(handlers::launchers::poll_agent_login),
        )
        .route(
            "/api/launchers/{launcher_id}/agent-login/{flow_id}/cancel",
            post(handlers::launchers::cancel_agent_login),
        )
        .route(
            "/api/launchers/{launcher_id}/agents/{agent_type}/install",
            post(handlers::launchers::install_agent),
        )
}

fn admin_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/admin/federation-policy",
            get(handlers::federation::policy::get_policy)
                .put(handlers::federation::policy::set_policy),
        )
        .route(
            "/api/admin/operations",
            get(handlers::admin::operational_stats),
        )
        .route("/api/admin/stats", get(handlers::admin::get_stats))
        .route("/api/admin/audit", get(crate::audit::list))
        .route("/api/admin/users", get(handlers::admin::list_users))
        .route("/api/admin/users/{id}", patch(handlers::admin::update_user))
        .route("/api/admin/sessions", get(handlers::admin::list_sessions))
        .route(
            "/api/admin/sessions/{id}",
            delete(handlers::admin::delete_session),
        )
        // Admin custom subdomains (docs/PORT_FORWARDING.md)
        .route(
            "/api/admin/subdomains",
            get(handlers::admin_subdomains::list_custom_subdomains)
                .post(handlers::admin_subdomains::create_custom_subdomain),
        )
        .route(
            "/api/admin/subdomains/{label}",
            delete(handlers::admin_subdomains::delete_custom_subdomain),
        )
        .route(
            "/api/admin/forwards",
            get(handlers::admin_subdomains::list_admin_forwards),
        )
}

/// Build the full application router: API routes, WebSocket endpoints,
/// rate-limited route groups, embedded frontend assets, and middleware.
pub fn build_router(app_state: Arc<AppState>) -> anyhow::Result<Router> {
    // Setup CORS
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    // The forward-host gate is the outermost layer; the main `app_state`
    // binding is consumed by `.with_state` below.
    let app_state_for_forward_gate = app_state.clone();
    let app_state_for_linked_gate = app_state.clone();
    let app_state_for_logging = app_state.clone();
    let app_state_for_redaction = app_state.clone();

    let max_video_bytes = app_state.max_video_mb as usize * 1024 * 1024;
    let max_audio_bytes = app_state.max_audio_mb as usize * 1024 * 1024;
    let rate_limited = rate_limited_routes(app_state.clone())?;

    Ok(Router::new()
        .merge(public_and_infra_routes()?)
        .merge(session_routes())
        .merge(agent_routes(max_video_bytes, max_audio_bytes))
        .merge(history_and_metrics_routes())
        .merge(auth_and_account_routes())
        .merge(scheduled_task_routes())
        .merge(websocket_routes())
        .merge(launcher_routes())
        .merge(admin_routes())
        .merge(handlers::secrets::router(app_state.clone()))
        // Add single unified state
        .with_state(app_state)
        // Merge rate-limited route groups
        .merge(rate_limited)
        // Serve embedded frontend assets with SPA fallback
        .merge(
            memory_serve::load!()
                .index_file(Some("/index.html"))
                .fallback(Some("/index.html"))
                .fallback_status(axum::http::StatusCode::OK)
                .html_cache_control(memory_serve::CacheControl::NoCache)
                .cache_control(memory_serve::CacheControl::Long)
                .into_router(),
        )
        .layer(axum::middleware::from_fn(unhashed_assets_no_cache))
        // Add CORS and cookie management
        .layer(axum::middleware::from_fn_with_state(
            app_state_for_redaction,
            crate::secrets::redaction::http_middleware,
        ))
        .layer(axum::middleware::from_fn(compress_json_reads))
        .layer(CookieManagerLayer::new())
        .layer(cors)
        // Outermost: requests for `{port}--{session}.{forward domain}` hosts
        // are reverse-proxied to the session's machine and never reach the
        // routes above (docs/PORT_FORWARDING.md).
        .layer(axum::middleware::from_fn_with_state(
            app_state_for_forward_gate,
            handlers::forward_proxy::forward_host_gate,
        ))
        // Outermost auth ceiling also covers forward hosts and SPA fallbacks.
        .layer(axum::middleware::from_fn_with_state(
            app_state_for_linked_gate,
            handlers::federation::linked_scope_gate,
        ))
        // Outside everything, so an error from any route or gate above is
        // sent typed to a client that asks for JSON.
        .layer(axum::middleware::from_fn(
            crate::errors::negotiate_error_body,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app_state_for_logging,
            crate::log_context::request_context,
        )))
}

#[cfg(test)]
mod tests {
    use super::is_content_hashed_asset;

    #[tokio::test]
    async fn compression_negotiates_only_for_ordinary_json_reads() {
        use super::*;
        use axum::body::Body;
        use tower::ServiceExt;

        let app = Router::new()
            .route("/api/sessions", get(|| async { Json("x".repeat(8192)) }))
            .route("/api/secrets", get(|| async { Json("x".repeat(8192)) }))
            .layer(axum::middleware::from_fn(compress_json_reads));
        for (path, accept, expected) in [
            ("/api/sessions", "gzip", Some("gzip")),
            ("/api/sessions", "br", Some("br")),
            ("/api/sessions", "identity", None),
            ("/api/secrets", "gzip", None),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::ACCEPT_ENCODING, accept)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .map(|value| value.to_str().unwrap()),
                expected
            );
        }
    }

    #[test]
    fn trunk_hashed_assets_are_hashed() {
        assert!(is_content_hashed_asset("/frontend-664e49a7ece9c11e.js"));
        assert!(is_content_hashed_asset(
            "/frontend-664e49a7ece9c11e_bg.wasm"
        ));
        assert!(is_content_hashed_asset("/base-545c8725d321f26d.css"));
        assert!(is_content_hashed_asset(
            "/session-rail-d36d37f1824f48ad.css"
        ));
        assert!(is_content_hashed_asset("/read-85951eaaefd4723.css"));
    }

    #[test]
    fn stable_url_assets_are_not_hashed() {
        assert!(!is_content_hashed_asset("/sw.js"));
        assert!(!is_content_hashed_asset("/katex-helper.js"));
        assert!(!is_content_hashed_asset("/index.html"));
    }
}
