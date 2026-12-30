use crate::errors::AppError;
use crate::models::{Message, NewDeletedSessionCosts, Session};
use crate::schema::{
    deleted_session_costs, messages, pending_inputs, pending_permission_requests, session_members,
    sessions, users,
};
use axum::http::{header, HeaderMap};
use chrono::NaiveDateTime;
use diesel::prelude::*;
use diesel::PgConnection;
use std::collections::{HashMap, HashSet};
use tracing::error;
use uuid::Uuid;

/// Parse an ISO timestamp cursor, accepting both the fractional
/// (`%Y-%m-%dT%H:%M:%S%.f`) and second-precision (`%Y-%m-%dT%H:%M:%S`)
/// forms emitted by the frontend's `js_sys::Date.toISOString()` and by the
/// backend's own `NaiveDateTime` serializer respectively. Shared by the REST
/// `list_messages` pagination cursors and the WebSocket replay watermark.
pub fn parse_iso_cursor(s: &str) -> Option<NaiveDateTime> {
    chrono::DateTime::parse_from_rfc3339(&shared::time::normalize_iso_utc(s))
        .ok()
        .map(|timestamp| timestamp.naive_utc())
}

/// The label to attribute a user by, preferring their chosen nickname (#1485).
///
/// `None` when the user set neither a nickname nor a name — the single source
/// of the nickname-then-name precedence, so every attribution surface resolves
/// it identically.
pub fn preferred_name(nickname: Option<&str>, name: Option<&str>) -> Option<String> {
    // The first *non-blank* of nickname-then-name. Filtering after `.or()`
    // would let a blank nickname shadow a real name and skip to email.
    [nickname, name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| shared::strings::is_non_empty(s))
        .map(str::to_string)
}

/// Minimal HTML escape for server-rendered pages: escapes the five text-node
/// and attribute metacharacters in a single pass. Single source for the
/// device-flow forms and the privacy page so a new interpolation site can't
/// fall behind on quoting (the privacy page previously skipped `'`).
pub fn escape_html_text(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Declared `Content-Type` of a raw-body upload, minus any `; …` parameters.
/// Single source for the raw-body endpoints (`show_media`, STT transcription)
/// so a new upload endpoint can't fall behind on parameter-stripping.
/// Rejects a missing, non-UTF8, or blank header with `400`.
pub fn request_content_type(headers: &HeaderMap) -> Result<&str, AppError> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| shared::strings::is_non_empty(s))
        .ok_or(AppError::BadRequest("missing Content-Type header"))
}

/// [`preferred_name`] falling back to the email when neither is set — used by
/// attribution surfaces that render a single name string (message bubbles).
pub fn display_name(nickname: Option<&str>, name: Option<&str>, email: &str) -> String {
    preferred_name(nickname, name).unwrap_or_else(|| email.to_string())
}

/// Display names for the senders of the user-role messages in `message_list`:
/// collect the distinct `user_id`s, load each user's identity columns, and map
/// to their [`display_name`]. Shared by the REST `list_messages` handler and
/// the WebSocket history replay so both enrich user messages identically.
/// Lookup failures degrade to an empty map rather than erroring.
pub fn sender_names(conn: &mut PgConnection, message_list: &[Message]) -> HashMap<Uuid, String> {
    let user_ids: Vec<Uuid> = message_list
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| m.user_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if user_ids.is_empty() {
        return HashMap::new();
    }
    users::table
        .filter(users::id.eq_any(&user_ids))
        .select((users::id, users::nickname, users::name, users::email))
        .load::<(Uuid, Option<String>, Option<String>, String)>(conn)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, nickname, name, email)| {
            (
                id,
                display_name(nickname.as_deref(), name.as_deref(), &email),
            )
        })
        .collect()
}

/// Load one user's display name in a single query, using the same
/// nickname-then-name-then-email precedence as [`display_name`].
/// Returns `None` when the user row is missing so callers keep their own
/// fallback label for unknown users.
pub fn user_display_name(conn: &mut PgConnection, user_id: Uuid) -> Option<String> {
    users::table
        .find(user_id)
        .select((users::nickname, users::name, users::email))
        .first::<(Option<String>, Option<String>, String)>(conn)
        .ok()
        .map(|(nickname, name, email)| display_name(nickname.as_deref(), name.as_deref(), &email))
}

/// Error type for helper operations
pub struct DeleteSessionError(String);

impl std::fmt::Debug for DeleteSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeleteSessionError({})", self.0)
    }
}

impl From<diesel::result::Error> for DeleteSessionError {
    fn from(err: diesel::result::Error) -> Self {
        DeleteSessionError(err.to_string())
    }
}

/// Delete a session and all associated data (messages, session_members).
/// Optionally records the session costs to deleted_session_costs for the owner.
///
/// Returns the number of deleted messages.
pub fn delete_session_with_data(
    conn: &mut PgConnection,
    session: &Session,
    record_costs: bool,
    manager: &crate::handlers::websocket::SessionManager,
) -> Result<usize, DeleteSessionError> {
    let deleted_messages = delete_session_rows(conn, session, record_costs)?;
    manager.forget_deleted_session(session.id);
    manager.broadcast_to_user(
        &session.user_id,
        shared::ServerToClient::WorkingGroupsChanged,
    );
    Ok(deleted_messages)
}

pub(crate) fn delete_session_rows(
    conn: &mut PgConnection,
    session: &Session,
    record_costs: bool,
) -> Result<usize, DeleteSessionError> {
    conn.transaction(|conn| {
        use crate::schema::{shared_host_sessions as workers, shared_hosts as hosts};
        if let Some(host) = workers::table
            .find(session.id)
            .select(workers::host_id)
            .first::<Uuid>(conn)
            .optional()?
        {
            hosts::table
                .find(host)
                .select(hosts::id)
                .for_update()
                .first::<Uuid>(conn)?;
            let in_use = workers::table
                .find(session.id)
                .for_update()
                .select((workers::desired_running, workers::phase))
                .first::<(bool, String)>(conn)
                .optional()?;
            if in_use.is_some_and(|(desired, phase)| desired || phase == "stopping") {
                return Err(DeleteSessionError("Shared worker teardown pending".into()));
            }
        }
        // Serialize competing deletes and use the usage committed at deletion.
        let Some(session) = sessions::table
            .find(session.id)
            .for_update()
            .first::<Session>(conn)
            .optional()?
        else {
            return Ok(0);
        };
        delete_locked_session_rows(conn, &session, record_costs)
    })
}

fn delete_locked_session_rows(
    conn: &mut PgConnection,
    session: &Session,
    record_costs: bool,
) -> Result<usize, DeleteSessionError> {
    let session_id = session.id;

    // Record the cost and tokens from deleted session if requested
    if record_costs {
        let has_usage =
            session.total_cost_usd > 0.0 || session.input_tokens > 0 || session.output_tokens > 0;

        if has_usage {
            diesel::insert_into(deleted_session_costs::table)
                .values(NewDeletedSessionCosts {
                    user_id: session.user_id,
                    cost_usd: session.total_cost_usd,
                    session_count: 1,
                    input_tokens: session.input_tokens,
                    output_tokens: session.output_tokens,
                    cache_creation_tokens: session.cache_creation_tokens,
                    cache_read_tokens: session.cache_read_tokens,
                })
                .on_conflict(deleted_session_costs::user_id)
                .do_update()
                .set((
                    deleted_session_costs::cost_usd
                        .eq(deleted_session_costs::cost_usd + session.total_cost_usd),
                    deleted_session_costs::session_count
                        .eq(deleted_session_costs::session_count + 1),
                    deleted_session_costs::input_tokens
                        .eq(deleted_session_costs::input_tokens + session.input_tokens),
                    deleted_session_costs::output_tokens
                        .eq(deleted_session_costs::output_tokens + session.output_tokens),
                    deleted_session_costs::cache_creation_tokens
                        .eq(deleted_session_costs::cache_creation_tokens
                            + session.cache_creation_tokens),
                    deleted_session_costs::cache_read_tokens
                        .eq(deleted_session_costs::cache_read_tokens + session.cache_read_tokens),
                    deleted_session_costs::updated_at.eq(diesel::dsl::now),
                ))
                .execute(conn)
                .map_err(|e| {
                    error!("Failed to record deleted session cost: {}", e);
                    DeleteSessionError(format!("Failed to record costs: {}", e))
                })?;
        }
    }

    // Delete messages
    let deleted_messages =
        diesel::delete(messages::table.filter(messages::session_id.eq(session_id)))
            .execute(conn)
            .map_err(|e| {
                error!("Failed to delete session messages: {}", e);
                DeleteSessionError(format!("Failed to delete messages: {}", e))
            })?;

    // Delete session_members
    diesel::delete(session_members::table.filter(session_members::session_id.eq(session_id)))
        .execute(conn)
        .map_err(|e| {
            error!("Failed to delete session members: {}", e);
            DeleteSessionError(format!("Failed to delete session members: {}", e))
        })?;

    // Delete pending_inputs
    diesel::delete(pending_inputs::table.filter(pending_inputs::session_id.eq(session_id)))
        .execute(conn)?;

    // Delete pending_permission_requests
    diesel::delete(
        pending_permission_requests::table
            .filter(pending_permission_requests::session_id.eq(session_id)),
    )
    .execute(conn)?;

    // Revoke any (non-expiring) launch tokens bound to this session so they
    // don't outlive the session row. See #932.
    crate::handlers::proxy_tokens::try_revoke_tokens_for_session(conn, session_id)?;

    // Delete the session
    diesel::delete(sessions::table.filter(sessions::id.eq(session_id)))
        .execute(conn)
        .map_err(|e| {
            error!("Failed to delete session: {}", e);
            DeleteSessionError(format!("Failed to delete session: {}", e))
        })?;

    Ok(deleted_messages)
}

/// Delete multiple sessions for a user (bulk delete for banning).
/// Does NOT record costs (banned users forfeit their cost history).
///
/// Returns (sessions_deleted, messages_deleted, members_deleted)
pub fn delete_user_sessions(
    conn: &mut PgConnection,
    user_id: Uuid,
    manager: &crate::handlers::websocket::SessionManager,
) -> Result<(usize, usize, usize), DeleteSessionError> {
    use crate::schema::shared_host_sessions as workers;
    let shared = workers::table
        .inner_join(sessions::table)
        .filter(sessions::user_id.eq(user_id))
        .select(workers::session_id)
        .order((workers::host_id, workers::session_id))
        .load::<Uuid>(conn)?;
    for id in shared {
        if let Some(super::shared_host_deletion::Request {
            socket_generation: Some(generation),
            ..
        }) = super::shared_host_deletion::request(conn, manager, id, false)?
        {
            manager.terminate_shared_proxy(id, generation);
        }
    }
    let (sessions_to_clear, deleted_sessions, deleted_messages, deleted_members) =
        conn.transaction::<_, DeleteSessionError, _>(|conn| {
            use crate::schema::shared_hosts as hosts;
            let assignments = workers::table
                .inner_join(sessions::table)
                .filter(sessions::user_id.eq(user_id))
                .select((workers::host_id, workers::session_id))
                .order((workers::host_id, workers::session_id))
                .load::<(Uuid, Uuid)>(conn)?;
            let host_ids: Vec<_> = assignments.iter().map(|(host, _)| *host).collect();
            let shared_ids: Vec<_> = assignments.iter().map(|(_, session)| *session).collect();
            hosts::table
                .filter(hosts::id.eq_any(host_ids))
                .select(hosts::id)
                .order(hosts::id)
                .for_update()
                .load::<Uuid>(conn)?;
            workers::table
                .filter(workers::session_id.eq_any(&shared_ids))
                .select(workers::session_id)
                .order((workers::host_id, workers::session_id))
                .for_update()
                .load::<Uuid>(conn)?;
            // Lock the exact roster being deleted.
            let session_ids: Vec<Uuid> = sessions::table
                .filter(sessions::user_id.eq(user_id))
                .filter(diesel::dsl::not(diesel::dsl::exists(
                    workers::table
                        .filter(workers::session_id.eq(sessions::id))
                        .filter(
                            workers::desired_running
                                .eq(true)
                                .or(workers::phase.eq("stopping"))
                                .or(workers::session_id.ne_all(&shared_ids)),
                        ),
                )))
                .select(sessions::id)
                .order(sessions::id.asc())
                .for_update()
                .load(conn)
                .map_err(|e| {
                    error!("Failed to get user sessions: {}", e);
                    DeleteSessionError(format!("Failed to get sessions: {}", e))
                })?;

            if session_ids.is_empty() {
                return Ok((session_ids, 0, 0, 0));
            }

            // Delete messages for all user's sessions
            let deleted_messages =
                diesel::delete(messages::table.filter(messages::session_id.eq_any(&session_ids)))
                    .execute(conn)
                    .map_err(|e| {
                        error!("Failed to delete user messages: {}", e);
                        DeleteSessionError(format!("Failed to delete messages: {}", e))
                    })?;

            // Delete session_members for all user's sessions
            let deleted_members = diesel::delete(
                session_members::table.filter(session_members::session_id.eq_any(&session_ids)),
            )
            .execute(conn)
            .map_err(|e| {
                error!("Failed to delete session members: {}", e);
                DeleteSessionError(format!("Failed to delete session members: {}", e))
            })?;

            // Delete all sessions
            let deleted_sessions =
                diesel::delete(sessions::table.filter(sessions::id.eq_any(&session_ids)))
                    .execute(conn)
                    .map_err(|e| {
                        error!("Failed to delete user sessions: {}", e);
                        DeleteSessionError(format!("Failed to delete sessions: {}", e))
                    })?;

            Ok((
                session_ids,
                deleted_sessions,
                deleted_messages,
                deleted_members,
            ))
        })?;

    for id in sessions_to_clear {
        if let Some(generation) = manager.current_connection_gen(&id) {
            manager.terminate_shared_proxy(id, generation);
        }
        manager.forget_deleted_session(id);
    }
    Ok((deleted_sessions, deleted_messages, deleted_members))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn failed_session_deletes_preserve_history_costs_and_tracking() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(conn, "rollback-delete");
            let session = crate::test_support::insert_session(conn, user.id, "rollback-delete");
            diesel::update(sessions::table.find(session.id))
                .set(sessions::input_tokens.eq(90))
                .execute(conn)?;
            diesel::sql_query(
                "INSERT INTO messages(session_id, user_id, role, content, agent_type)
                 VALUES ($1, $2, 'assistant', '{}', 'claude')",
            )
            .bind::<diesel::sql_types::Uuid, _>(session.id)
            .bind::<diesel::sql_types::Uuid, _>(user.id)
            .execute(conn)?;
            // Inject a foreign-key rejection at the final DELETE. PostgreSQL
            // forbids a temporary table from referencing a permanent table.
            diesel::sql_query(
                "CREATE TABLE test_session_delete_guard (id uuid REFERENCES sessions(id))",
            )
            .execute(conn)?;
            diesel::sql_query("INSERT INTO test_session_delete_guard VALUES ($1)")
                .bind::<diesel::sql_types::Uuid, _>(session.id)
                .execute(conn)?;

            let manager = crate::handlers::websocket::SessionManager::new();
            manager.record_ack_seq(session.id, 7);
            assert!(delete_session_with_data(conn, &session, true, &manager).is_err());
            assert!(delete_user_sessions(conn, user.id, &manager).is_err());
            assert_eq!(manager.last_ack_seq(session.id), 7);
            assert_eq!(
                messages::table
                    .filter(messages::session_id.eq(session.id))
                    .count()
                    .get_result::<i64>(conn)?,
                1
            );
            assert_eq!(
                deleted_session_costs::table
                    .filter(deleted_session_costs::user_id.eq(user.id))
                    .count()
                    .get_result::<i64>(conn)?,
                0
            );

            diesel::sql_query("DROP TABLE test_session_delete_guard").execute(conn)?;
            assert_eq!(
                delete_session_with_data(conn, &session, true, &manager).unwrap(),
                1
            );
            assert_eq!(
                delete_session_with_data(conn, &session, true, &manager).unwrap(),
                0
            );
            assert_eq!(manager.last_ack_seq(session.id), 0);
            assert_eq!(
                deleted_session_costs::table
                    .filter(deleted_session_costs::user_id.eq(user.id))
                    .select((
                        deleted_session_costs::session_count,
                        deleted_session_costs::input_tokens
                    ))
                    .first::<(i32, i64)>(conn)?,
                (1, 90)
            );
            Ok(())
        });
    }

    #[test]
    fn successful_delete_reclaims_session_tracking() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "reclaim-delete");
        let session = crate::test_support::insert_session(&mut conn, user.id, "reclaim-delete");
        let manager = crate::handlers::websocket::SessionManager::new();
        manager.record_ack_seq(session.id, 42);
        manager.add_subagent_tokens(session.id, 123);
        delete_session_with_data(&mut conn, &session, false, &manager).unwrap();
        assert_eq!(manager.last_ack_seq(session.id), 0);
        assert_eq!(manager.subagent_tokens(session.id), 0);
        diesel::delete(users::table.find(user.id))
            .execute(&mut conn)
            .unwrap();
    }

    #[test]
    fn nickname_is_preferred_then_name_then_email() {
        assert_eq!(
            display_name(Some("mopps"), Some("Matt"), "matt@example.com"),
            "mopps"
        );
        assert_eq!(display_name(None, Some("Matt"), "matt@example.com"), "Matt");
        assert_eq!(
            display_name(None, None, "matt@example.com"),
            "matt@example.com"
        );
    }

    /// A blank/whitespace nickname or name must fall through, not render as an
    /// invisible label.
    #[test]
    fn blank_values_fall_through() {
        assert_eq!(display_name(Some("  "), Some("Matt"), "e@x.com"), "Matt");
        assert_eq!(display_name(Some(""), None, "e@x.com"), "e@x.com");
        assert_eq!(preferred_name(Some("   "), Some("  ")), None);
        // Preferred label is trimmed, not just non-empty-checked.
        assert_eq!(
            preferred_name(Some("  mopps  "), None).as_deref(),
            Some("mopps")
        );
    }

    #[test]
    fn preferred_name_is_none_only_when_both_absent() {
        assert_eq!(preferred_name(None, None), None);
        assert_eq!(preferred_name(None, Some("Matt")).as_deref(), Some("Matt"));
    }

    #[test]
    fn parse_iso_cursor_accepts_fractional_seconds() {
        let parsed = parse_iso_cursor("2026-05-17T12:34:56.789").expect("parse");
        assert_eq!(
            parsed.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            "2026-05-17 12:34:56.789"
        );
    }

    #[test]
    fn parse_iso_cursor_accepts_second_precision() {
        let parsed = parse_iso_cursor("2026-05-17T12:34:56").expect("parse");
        assert_eq!(
            parsed.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2026-05-17 12:34:56"
        );
    }

    #[test]
    fn parse_iso_cursor_strips_trailing_z() {
        // js_sys::Date::to_iso_string emits a trailing 'Z' marker; the
        // NaiveDateTime parser rejects timezone info, so the helper must
        // trim it. Otherwise frontend-emitted timestamps would all 400.
        let parsed = parse_iso_cursor("2026-05-17T12:34:56.789Z").expect("parse");
        assert_eq!(
            parsed.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            "2026-05-17 12:34:56.789"
        );
    }

    #[test]
    fn parse_iso_cursor_rejects_garbage() {
        assert!(parse_iso_cursor("not-a-timestamp").is_none());
        assert!(parse_iso_cursor("").is_none());
    }

    #[test]
    fn escape_html_text_escapes_all_metacharacters() {
        assert_eq!(escape_html_text(r#"<>&"'"#), "&lt;&gt;&amp;&quot;&#39;");
    }

    #[test]
    fn escape_html_text_leaves_plain_text_untouched() {
        assert_eq!(escape_html_text("Agent Portal"), "Agent Portal");
        assert_eq!(escape_html_text(""), "");
    }

    fn headers_with_content_type(value: &HeaderValue) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, value.clone());
        headers
    }

    #[test]
    fn request_content_type_passes_plain_value_through() {
        let headers = headers_with_content_type(&HeaderValue::from_static("audio/webm"));
        assert_eq!(request_content_type(&headers).unwrap(), "audio/webm");
    }

    #[test]
    fn request_content_type_strips_parameters_and_trims() {
        let headers =
            headers_with_content_type(&HeaderValue::from_static("audio/webm;codecs=opus"));
        assert_eq!(request_content_type(&headers).unwrap(), "audio/webm");
        let headers =
            headers_with_content_type(&HeaderValue::from_static("  text/html ; charset=utf-8 "));
        assert_eq!(request_content_type(&headers).unwrap(), "text/html");
    }

    #[test]
    fn request_content_type_rejects_missing_blank_and_non_utf8() {
        assert!(matches!(
            request_content_type(&HeaderMap::new()),
            Err(AppError::BadRequest(_))
        ));
        let headers = headers_with_content_type(&HeaderValue::from_static("   "));
        assert!(matches!(
            request_content_type(&headers),
            Err(AppError::BadRequest(_))
        ));
        let headers = headers_with_content_type(
            &HeaderValue::from_bytes(&[0xff]).expect("obs-text is a valid header byte"),
        );
        assert!(matches!(
            request_content_type(&headers),
            Err(AppError::BadRequest(_))
        ));
    }
}
