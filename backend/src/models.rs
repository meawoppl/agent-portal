use chrono::{DateTime, NaiveDateTime, Utc};
use diesel::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::db::jsonb::JsonVec;

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::users)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub is_admin: bool,
    pub disabled: bool,
    pub ban_reason: Option<String>,
    pub notification_prefs: Option<crate::db::jsonb::NotificationPrefsJson>,
    /// Optional display label shown in message attribution instead of `name`
    /// (#1485). A cosmetic preference — auth, membership and admin views keep
    /// the real `name`/`email`.
    pub nickname: Option<String>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::users)]
pub struct NewUser {
    pub email: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

/// A login identity: one (provider, subject) pair belonging to a user (#1535).
///
/// Identity lives here rather than on `users` so one account can hold several
/// providers. `subject` is the provider's immutable id for the person (OIDC
/// `sub`, GitHub's numeric id as text) — deliberately never the email, which
/// can change hands.
#[derive(Debug, Queryable, Selectable, Clone)]
#[diesel(table_name = crate::schema::user_identities)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct UserIdentity {
    pub id: Uuid,
    pub user_id: Uuid,
    pub provider: String,
    pub subject: String,
    pub email: Option<String>,
    pub created_at: NaiveDateTime,
    pub handle: Option<String>,
    pub email_verified: bool,
    pub last_seen_at: Option<NaiveDateTime>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::user_identities)]
pub struct NewUserIdentity {
    pub user_id: Uuid,
    pub provider: String,
    pub subject: String,
    pub email: Option<String>,
    pub handle: Option<String>,
    pub email_verified: bool,
    pub last_seen_at: Option<NaiveDateTime>,
}

#[derive(Debug, Queryable, Selectable, Clone)]
#[diesel(table_name = crate::schema::portal_connections)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct PortalConnection {
    pub id: Uuid,
    pub user_id: Uuid,
    pub portal_origin: String,
    pub instance_id: Uuid,
    pub remote_user_id: Uuid,
    pub remote_email: String,
    pub label: String,
    pub scope: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Insertable, AsChangeset)]
#[diesel(table_name = crate::schema::portal_connections)]
pub struct NewPortalConnection {
    pub user_id: Uuid,
    pub portal_origin: String,
    pub instance_id: Uuid,
    pub remote_user_id: Uuid,
    pub remote_email: String,
    pub label: String,
    pub scope: String,
}

/// WIRE-SHAPE WARNING: this model is `#[serde(flatten)]`-ed onto the
/// `GET /api/sessions` response (`SessionWithRole` in `handlers/sessions.rs`),
/// so **adding a column here silently adds a field to that endpoint** — and a
/// column whose name collides with an explicit sibling field emits a duplicate
/// JSON key that empties the frontend session list (#1454/#1456). Any field
/// added below is an API change: audit the wire shape and keep the round-trip
/// guard test (`sessions_response_roundtrips_with_launcher_version_present`)
/// green.
#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::sessions)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Session {
    pub id: Uuid,
    pub user_id: Uuid,
    pub session_name: String,
    pub session_key: String,
    pub working_directory: String,
    pub status: String,
    pub last_activity: NaiveDateTime,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub git_branch: Option<String>,
    pub total_cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub client_version: Option<String>,
    pub input_seq: i64,
    pub hostname: String,
    pub launcher_id: Option<Uuid>,
    pub pr_url: Option<String>,
    pub agent_type: String,
    pub repo_url: Option<String>,
    pub scheduled_task_id: Option<Uuid>,
    pub paused: bool,
    pub claude_args: JsonVec<String>,
    pub launch_failure_count: i32,
    pub last_launch_attempt_at: Option<NaiveDateTime>,
    pub launch_lease_until: Option<NaiveDateTime>,
    /// All open PRs in the repo as a JSON array of `shared::PrRef`
    /// (`[{number,url,branch}]`). Surfaces on the wire via `SessionWithRole`'s
    /// flatten, where the frontend deserializes it into `Vec<PrRef>`.
    pub open_prs: JsonVec<shared::PrRef>,
    /// When this session was last archived to long-term storage (#1258).
    /// `None` = never; the sweep re-archives when `last_activity` advances
    /// past this.
    pub archived_at: Option<NaiveDateTime>,
    /// Most recently observed model id for this session (last turn wins), e.g.
    /// `"claude-opus-4-8"`. Written from the per-turn metrics path when it
    /// changes so the dashboard rail can render a compact model watermark on
    /// the session pill. `None` until the first turn with a known model. See
    /// `handlers::websocket::turn_metrics`.
    pub last_model: Option<String>,
    /// Version reported by the launcher that spawned this session, captured
    /// at session-create time (see `NewSessionWithId::launcher_version`).
    /// `None` for proxy-direct (non-launcher) sessions.
    pub launcher_version: Option<String>,
    pub forked_from_session_id: Option<Uuid>,
    pub fork_point_turn_id: Option<String>,
    /// True until the forked proxy first registers. Reconcile must replay the
    /// fork recipe while this is true rather than resume the empty new id.
    pub fork_launch_pending: bool,
    pub fork_create_worktree: bool,
    /// Most recent accepted input sent into this session. Unlike
    /// `last_activity`, agent output does not advance this timestamp.
    pub last_messaged_at: NaiveDateTime,
    #[serde(skip)]
    pub history_restore: Option<crate::db::jsonb::HistoryRestoreJson>,
    pub spawned_by: Option<Uuid>,
    pub spawn_depth: i32,
    #[serde(skip)]
    pub spawn_idle_timeout_seconds: Option<i32>,
    #[serde(skip)]
    pub spawn_stop_on_parent_end: bool,
}

/// Insertable session that specifies the ID (so we can use Claude's session ID)
#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::sessions)]
pub struct NewSessionWithId {
    pub id: Uuid,
    pub user_id: Uuid,
    pub session_name: String,
    pub session_key: String,
    pub working_directory: String,
    pub status: String,
    pub git_branch: Option<String>,
    pub client_version: Option<String>,
    pub hostname: String,
    pub launcher_id: Option<Uuid>,
    pub agent_type: String,
    pub repo_url: Option<String>,
    pub scheduled_task_id: Option<Uuid>,
    pub paused: bool,
    pub claude_args: JsonVec<String>,
    /// The launcher's self-reported version at the moment this session was
    /// created, resolved from the in-memory launcher registry
    /// (`LauncherConnection.version`). Captured here — alongside `launcher_id`
    /// — because the registry entry is gone by the time the archival sweep
    /// runs, so the session row is the only durable carrier for launcher
    /// provenance. Semantics: **last-known-at-launch**. If the launcher later
    /// auto-updates and restarts mid-session, this value is *not* refreshed;
    /// it records the version that actually spawned the proxy. `None` for
    /// non-launcher sessions or if the launcher is somehow not in the registry.
    pub launcher_version: Option<String>,
}

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::messages)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct Message {
    pub id: Uuid,
    pub session_id: Uuid,
    pub role: String,
    pub content: String,
    pub created_at: NaiveDateTime,
    pub user_id: Uuid,
    pub agent_type: String,
    pub provenance_kind: Option<String>,
    pub provenance_session_id: Option<Uuid>,
    pub provenance_agent_type: Option<String>,
    /// Original record clock; display only, never replay/retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_created_at: Option<NaiveDateTime>,
}

impl Message {
    /// Who produced this message, mapped from the durable columns to the typed
    /// [`shared::MessageSource`] (portal-meta sidecar, see
    /// `docs/PORTAL_META_SIDECAR.md`). Inter-agent provenance wins (it is itself
    /// a `portal`-role row); otherwise the role decides. `sender_name` is the
    /// resolved display name for user-role messages. Returns `None` for the
    /// session's own agent output (assistant/system/result/error).
    pub fn message_source(&self, sender_name: Option<String>) -> Option<shared::MessageSource> {
        if let (Some("inter_agent"), Some(session_id), Some(agent_type)) = (
            self.provenance_kind.as_deref(),
            self.provenance_session_id,
            self.provenance_agent_type.as_deref(),
        ) {
            return Some(shared::MessageSource::Agent {
                session_id,
                agent_type: agent_type.to_string(),
            });
        }
        match self.role.as_str() {
            "user" => Some(shared::MessageSource::Human {
                account_id: self.user_id,
                name: sender_name.unwrap_or_default(),
            }),
            "portal" => Some(shared::MessageSource::Portal),
            _ => None,
        }
    }

    /// ISO-8601 microsecond timestamp matching the wire format the frontend's
    /// reconnect watermark + `replay_history` parser expect.
    pub fn created_at_iso(&self) -> String {
        self.created_at.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }

    /// Build the typed [`shared::PortalMeta`] sidecar for this row. The backend
    /// populates persisted clocks and attribution; `delivery` is frontend-owned.
    pub fn portal_meta(&self, sender_name: Option<String>) -> shared::PortalMeta {
        shared::PortalMeta {
            message_id: Some(self.id),
            source_created_at: self.source_created_at.map(|time| {
                time.and_utc()
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
            }),
            created_at: Some(self.created_at_iso()),
            source: self.message_source(sender_name),
            delivery: None,
        }
    }
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::messages)]
pub struct NewMessage {
    pub session_id: Uuid,
    pub role: String,
    pub content: String,
    pub user_id: Uuid,
    pub agent_type: String,
    pub provenance_kind: Option<String>,
    pub provenance_session_id: Option<Uuid>,
    pub provenance_agent_type: Option<String>,
}

/// Historical records can carry an original clock without changing ordinary
/// live inserts, whose missing source time remains explicitly unknown.
#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::messages)]
pub struct NewHistoricalMessage {
    #[diesel(embed)]
    pub message: NewMessage,
    pub created_at: NaiveDateTime,
    pub source_created_at: Option<NaiveDateTime>,
}

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::session_edit_stack_items)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct SessionEditStackItem {
    pub id: Uuid,
    pub session_id: Uuid,
    pub created_by: Uuid,
    pub title: String,
    pub body: String,
    pub source: Option<serde_json::Value>,
    pub context: Option<serde_json::Value>,
    pub image_data_url: Option<String>,
    pub status: String,
    pub sent_client_msg_id: Option<Uuid>,
    pub sent_at: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::session_edit_stack_items)]
pub struct NewSessionEditStackItem {
    /// `None` takes the column default.
    pub id: Option<Uuid>,
    pub session_id: Uuid,
    pub created_by: Uuid,
    pub title: String,
    pub body: String,
    pub source: Option<serde_json::Value>,
    pub context: Option<serde_json::Value>,
    pub image_data_url: Option<String>,
}

// ============================================================================
// Proxy Auth Token Models
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize)]
#[diesel(table_name = crate::schema::proxy_auth_tokens)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ProxyAuthToken {
    pub id: Uuid,
    pub user_id: Uuid,
    pub name: String,
    pub token_hash: String,
    pub created_at: NaiveDateTime,
    pub last_used_at: Option<NaiveDateTime>,
    /// `None` means the token has no row-level expiry. Session launch tokens
    /// track their session lifetime; live launcher credentials are rotated to
    /// expiring replacements after registration.
    pub expires_at: Option<NaiveDateTime>,
    pub revoked: bool,
    /// Session whose proxy holds this token, if it is a launch token. Used to
    /// revoke the token when that session terminates.
    pub session_id: Option<Uuid>,
    /// Present only for linked clients; legacy verification must reject these rows.
    pub scope: Option<String>,
    pub linked_grant_id: Option<Uuid>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::proxy_auth_tokens)]
pub struct NewProxyAuthToken {
    pub user_id: Uuid,
    pub name: String,
    pub token_hash: String,
    /// `None` mints a non-expiring token.
    pub expires_at: Option<NaiveDateTime>,
}

/// A push-notification subscription (mobile-apps plan §8.3).
///
/// One row per `(user_id, endpoint_or_token)`. `platform` stores the
/// `PushPlatform` snake_case string (`webpush` | `apns` | `fcm`); Web Push rows
/// carry `p256dh`/`auth`, native rows leave them `None`. `disabled_at` marks a
/// dead endpoint (pruned on a 404/410) without deleting the row, so a
/// re-registration can revive it by clearing the timestamp.
#[derive(Debug, Queryable, Selectable, Clone)]
#[diesel(table_name = crate::schema::push_subscriptions)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct PushSubscription {
    pub id: Uuid,
    pub user_id: Uuid,
    pub platform: String,
    pub endpoint_or_token: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub device_label: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub disabled_at: Option<DateTime<Utc>>,
}

impl PushSubscription {
    /// Parse the stored `platform` string into the typed [`PushPlatform`].
    ///
    /// This is the single read-side conversion boundary for the `platform`
    /// column: interior code (transport dispatch, per-transport guards) matches
    /// on the returned enum rather than re-parsing the raw string, so a typo can
    /// no longer silently miss.
    ///
    /// **Unknown-value policy:** returns `None` for a value that is not one of
    /// the known platforms. Rows are only ever written from a typed
    /// [`PushPlatform`], so `None` means legacy/corrupt data; callers
    /// skip-with-log (fall through to the log transport) rather than panicking —
    /// matching the historical fallthrough behavior.
    pub fn platform_kind(&self) -> Option<shared::api::PushPlatform> {
        shared::api::PushPlatform::from_wire(&self.platform)
    }
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::push_subscriptions)]
pub struct NewPushSubscription {
    pub user_id: Uuid,
    pub platform: String,
    pub endpoint_or_token: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub device_label: Option<String>,
}

// ============================================================================
// Pending Permission Request Models
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::pending_permission_requests)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct PendingPermissionRequest {
    pub id: Uuid,
    pub session_id: Uuid,
    pub request_id: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    pub permission_suggestions: Option<JsonVec<shared::PermissionSuggestion>>,
    pub created_at: NaiveDateTime,
    pub proxy_generation: Option<Uuid>,
    pub fresh_human_required: bool,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::pending_permission_requests)]
pub struct NewPendingPermissionRequest {
    pub session_id: Uuid,
    pub request_id: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    pub permission_suggestions: Option<JsonVec<shared::PermissionSuggestion>>,
}

// ============================================================================
// Deleted Session Costs Models
// ============================================================================

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::deleted_session_costs)]
pub struct NewDeletedSessionCosts {
    pub user_id: Uuid,
    pub cost_usd: f64,
    pub session_count: i32,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
}

// ============================================================================
// Session Member Models
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::session_members)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct SessionMember {
    pub id: Uuid,
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub role: String,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::session_members)]
pub struct NewSessionMember {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub role: String,
}

// ============================================================================
// Pending Input Models (for reliable frontend->proxy message delivery)
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::pending_inputs)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct PendingInput {
    pub id: Uuid,
    pub session_id: Uuid,
    pub seq_num: i64,
    pub content: String,
    pub created_at: NaiveDateTime,
    pub send_mode: String,
    /// Browser outbox delivery-tracking id (#1236). Persisted so replay
    /// keeps delivery tracking and resends can be deduplicated across a
    /// backend restart. `None` for non-browser inputs.
    pub client_msg_id: Option<Uuid>,
    /// Optional per-turn effort override selected in the prompt bar. Persisted
    /// with the pending input so reconnect replay preserves the turn settings.
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::pending_inputs)]
pub struct NewPendingInput {
    pub session_id: Uuid,
    pub seq_num: i64,
    pub content: String,
    pub send_mode: String,
    pub client_msg_id: Option<Uuid>,
    pub reasoning_effort: Option<String>,
}

// ============================================================================
// Scheduled Task Models
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::scheduled_tasks)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ScheduledTask {
    pub id: Uuid,
    pub user_id: Uuid,
    pub name: String,
    pub cron_expression: String,
    pub timezone: String,
    pub hostname: String,
    pub working_directory: String,
    pub prompt: String,
    pub claude_args: JsonVec<String>,
    pub agent_type: String,
    pub enabled: bool,
    pub max_runtime_minutes: i32,
    pub last_session_id: Option<Uuid>,
    pub last_run_at: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub session_mode: String,
    pub worktree_mode: String,
    pub worktree_branch: Option<String>,
    pub session_name: Option<String>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::scheduled_tasks)]
pub struct NewScheduledTask {
    pub user_id: Uuid,
    pub name: String,
    pub cron_expression: String,
    pub timezone: String,
    pub hostname: String,
    pub working_directory: String,
    pub prompt: String,
    pub claude_args: JsonVec<String>,
    pub agent_type: String,
    pub max_runtime_minutes: i32,
    pub session_mode: String,
    pub worktree_mode: String,
    pub worktree_branch: Option<String>,
    pub session_name: Option<String>,
}

/// Partial update for a scheduled task. `None` fields are left unchanged
/// (Diesel skips them with the default `treat_none_as_null = false`); all
/// columns here are NOT NULL, so there is no set-to-null case to represent.
#[derive(Debug, AsChangeset)]
#[diesel(table_name = crate::schema::scheduled_tasks)]
pub struct ScheduledTaskChangeset {
    pub name: Option<String>,
    pub cron_expression: Option<String>,
    pub timezone: Option<String>,
    pub hostname: Option<String>,
    pub working_directory: Option<String>,
    pub prompt: Option<String>,
    pub claude_args: Option<JsonVec<String>>,
    pub agent_type: Option<String>,
    pub enabled: Option<bool>,
    pub max_runtime_minutes: Option<i32>,
    pub session_mode: Option<String>,
    pub worktree_mode: Option<String>,
    pub worktree_branch: Option<Option<String>>,
    pub session_name: Option<Option<String>>,
}

// ============================================================================
// Session Continuation Models
// ============================================================================

#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::session_continuations)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct SessionContinuation {
    pub id: Uuid,
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub launcher_id: Uuid,
    pub reset_at: DateTime<Utc>,
    pub prompt: String,
    pub status: String,
    pub source_message: Option<String>,
    pub last_error: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub scheduled_at: Option<NaiveDateTime>,
    pub fired_at: Option<NaiveDateTime>,
    pub dropped_at: Option<NaiveDateTime>,
    pub cancelled_at: Option<NaiveDateTime>,
    /// Why the continuation exists: `"limit"` (usage-limit reset, the historical
    /// default) or `"overloaded"` (auto-retry after a transient 529). See
    /// `shared::CONTINUATION_REASON_*`.
    pub reason: String,
    #[serde(skip)]
    pub applied_input_seq: Option<i64>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::session_continuations)]
pub struct NewSessionContinuation {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub launcher_id: Uuid,
    pub reset_at: DateTime<Utc>,
    pub prompt: String,
    pub status: String,
    pub source_message: Option<String>,
    pub reason: String,
}

// ============================================================================
// Port Forward Models (docs/PORT_FORWARDING.md)
// ============================================================================

/// The session's single forwarded port (`agent-portal forward <port>`; at most
/// one row per session). The backend only tunnels this port; the row dies with
/// the session (`ON DELETE CASCADE`).
#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::session_forwards)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct SessionForward {
    pub id: Uuid,
    pub session_id: Uuid,
    pub port: i32,
    pub created_at: NaiveDateTime,
    /// When true the forward-origin serves without the token-handoff auth —
    /// anyone with the URL reaches the service (owner opt-in).
    pub public: bool,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::session_forwards)]
pub struct NewSessionForward {
    pub session_id: Uuid,
    pub port: i32,
}

/// A session's stable subdomain label (the LUT that maps a `Host`-header label
/// back to its session). Allocated on first forward, kept across close/reopen,
/// cascade-deleted with the session. See `forwards::ensure_subdomain_label`.
#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::forward_subdomains)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ForwardSubdomain {
    pub label: String,
    pub session_id: Uuid,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::forward_subdomains)]
pub struct NewForwardSubdomain {
    pub label: String,
    pub session_id: Uuid,
}

/// An admin-assigned custom subdomain label that routes to a session's forward
/// alongside its auto label. One per session; cascade-deleted with the session.
#[derive(Debug, Queryable, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::custom_subdomains)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct CustomSubdomain {
    pub label: String,
    pub session_id: Uuid,
    pub created_by: Option<Uuid>,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::custom_subdomains)]
pub struct NewCustomSubdomain {
    pub label: String,
    pub session_id: Uuid,
    pub created_by: Option<Uuid>,
}

// ============================================================================
// Turn Metrics Models (per-turn performance metrics; PR 1 of N)
// ============================================================================

/// One row in `turn_metrics`. Persisted per user-input → terminator. See the
/// `2026-05-27-184255_add_turn_metrics` migration for column semantics. The
/// table is a durable per-user archive: it's outside the `MESSAGE_RETENTION_DAYS`
/// sweep, and `2026-06-04-120001_decouple_turn_metrics_from_sessions` made
/// `session_id` nullable with `ON DELETE SET NULL` (was `NOT NULL`/`CASCADE`) so
/// a row survives its session's deletion. Ownership now lives on `user_id`.
#[derive(Debug, Queryable, QueryableByName, Selectable, Serialize, Deserialize, Clone)]
#[diesel(table_name = crate::schema::turn_metrics)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct TurnMetric {
    pub id: Uuid,
    pub session_id: Option<Uuid>,
    pub user_message_id: Option<Uuid>,
    pub agent_type: String,
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub started_at: DateTime<Utc>,
    pub first_token_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub ttft_ms: Option<i64>,
    pub total_duration_ms: Option<i64>,
    pub generation_duration_ms: Option<i64>,
    pub max_inter_token_gap_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub thinking_tokens: i64,
    pub stop_reason: Option<String>,
    pub is_error: bool,
    pub tool_call_count: i32,
    pub stream_restarts: i32,
    pub total_cost_usd: Option<f64>,
    pub created_at: DateTime<Utc>,
    pub user_id: Uuid,
    pub subagent_tokens: i64,
    pub model_context_window: Option<i64>,
    pub context_snapshot_tokens: Option<i64>,
}

impl TurnMetric {
    /// Map a DB `TurnMetric` row into the wire-facing `shared::TurnMetrics`
    /// shape. Field-by-field rather than `From` impl so the two structs stay
    /// explicitly synchronized without one silently picking up a stray field
    /// from the other. Shared by the REST turn-metrics handlers and the
    /// WebSocket persist-and-broadcast path.
    pub fn into_wire(self) -> shared::TurnMetrics {
        shared::TurnMetrics {
            id: Some(self.id),
            // Nullable in the DB (orphaned-from-session rows); the wire shape
            // keeps a non-null `Uuid`, so fall back to nil for rows whose
            // session is gone. Freshly inserted rows always carry one.
            session_id: self.session_id.unwrap_or_default(),
            user_message_id: self.user_message_id,
            agent_type: shared::AgentType::parse_or_default(&self.agent_type),
            model: self.model,
            service_tier: self.service_tier,
            started_at: self.started_at,
            first_token_at: self.first_token_at,
            completed_at: self.completed_at,
            ttft_ms: self.ttft_ms,
            total_duration_ms: self.total_duration_ms,
            generation_duration_ms: self.generation_duration_ms,
            max_inter_token_gap_ms: self.max_inter_token_gap_ms,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens,
            thinking_tokens: self.thinking_tokens,
            subagent_tokens: self.subagent_tokens,
            stop_reason: self.stop_reason,
            is_error: self.is_error,
            tool_call_count: self.tool_call_count,
            stream_restarts: self.stream_restarts,
            total_cost_usd: self.total_cost_usd,
            model_context_window: self.model_context_window,
            context_snapshot_tokens: self.context_snapshot_tokens,
        }
    }
}

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::turn_metrics)]
pub struct NewTurnMetric {
    pub id: Option<Uuid>,
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub user_message_id: Option<Uuid>,
    pub agent_type: String,
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub started_at: DateTime<Utc>,
    pub first_token_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub ttft_ms: Option<i64>,
    pub total_duration_ms: Option<i64>,
    pub generation_duration_ms: Option<i64>,
    pub max_inter_token_gap_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub thinking_tokens: i64,
    pub subagent_tokens: i64,
    pub stop_reason: Option<String>,
    pub is_error: bool,
    pub tool_call_count: i32,
    pub stream_restarts: i32,
    pub total_cost_usd: Option<f64>,
    pub model_context_window: Option<i64>,
    pub context_snapshot_tokens: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, provenance_kind: Option<&str>) -> Message {
        Message {
            source_created_at: None,
            id: Uuid::nil(),
            session_id: Uuid::nil(),
            role: role.to_string(),
            content: "{}".to_string(),
            created_at: NaiveDateTime::default(),
            user_id: Uuid::from_u128(7),
            agent_type: "claude".to_string(),
            provenance_kind: provenance_kind.map(str::to_string),
            provenance_session_id: provenance_kind.map(|_| Uuid::from_u128(9)),
            provenance_agent_type: provenance_kind.map(|_| "codex".to_string()),
        }
    }

    #[test]
    fn message_source_maps_columns_to_typed_source() {
        use shared::MessageSource;

        // Inter-agent provenance wins, even though the row is portal-role.
        assert_eq!(
            msg("portal", Some("inter_agent")).message_source(None),
            Some(MessageSource::Agent {
                session_id: Uuid::from_u128(9),
                agent_type: "codex".to_string(),
            })
        );
        // User row → Human, carrying the resolved display name.
        assert_eq!(
            msg("user", None).message_source(Some("Matt".to_string())),
            Some(MessageSource::Human {
                account_id: Uuid::from_u128(7),
                name: "Matt".to_string(),
            })
        );
        // Plain portal row (no provenance) → Portal.
        assert_eq!(
            msg("portal", None).message_source(None),
            Some(MessageSource::Portal)
        );
        // The session's own agent output carries no source.
        assert!(msg("assistant", None).message_source(None).is_none());
    }

    #[test]
    fn native_display_clock_is_separate_from_server_replay_clock() {
        let mut message = msg("assistant", None);
        let native = chrono::DateTime::from_timestamp_millis(1_700_000_003_200).unwrap();
        message.created_at = chrono::Utc::now().naive_utc();
        message.source_created_at = Some(native.naive_utc());
        let meta = message.portal_meta(None);
        assert_eq!(meta.created_at, Some(message.created_at_iso()));
        assert_eq!(
            meta.source_created_at,
            Some(native.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
        );
        assert_ne!(
            shared::created_at_iso(Some(&meta)),
            shared::display_at_iso(Some(&meta))
        );
    }

    #[test]
    fn portal_meta_carries_persisted_clocks_and_source() {
        let meta = msg("user", None).portal_meta(Some("Matt".to_string()));
        assert!(meta.created_at.is_some());
        assert!(meta.source.is_some());
        // Delivery is frontend-owned — the backend never sets it.
        assert!(meta.delivery.is_none());
    }

    fn push_sub(platform: &str) -> PushSubscription {
        PushSubscription {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            platform: platform.to_string(),
            endpoint_or_token: "e".to_string(),
            p256dh: None,
            auth: None,
            device_label: None,
            created_at: chrono::Utc::now(),
            last_success_at: None,
            disabled_at: None,
        }
    }

    #[test]
    fn platform_kind_parses_every_known_platform() {
        use shared::api::PushPlatform;
        for p in [PushPlatform::Webpush, PushPlatform::Apns, PushPlatform::Fcm] {
            assert_eq!(push_sub(p.as_wire()).platform_kind(), Some(p));
        }
    }

    #[test]
    fn platform_kind_returns_none_for_legacy_or_corrupt_value() {
        // Unknown-value policy: never panic — hand back None so the dispatcher
        // skips-with-log rather than mis-routing a legacy/corrupt row.
        assert_eq!(push_sub("mms").platform_kind(), None);
        assert_eq!(push_sub("").platform_kind(), None);
    }
}
